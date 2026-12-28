# Operations

## Data layout

| Path | Content |
|---|---|
| `<home>` (default `~/.local/share/ccmem`, override with `--home` / `CCMEM_HOME`) | data root, 0700 |
| `<home>/config.toml` | global config (unknown keys are rejected) |
| `<home>/registry.sqlite3` | enrolled projects, extra roots, session pins, known files, quarantine |
| `<home>/budget.sqlite3` | allowances and reservations |
| `<store>/memory.sqlite3` | per-project store (`--store` at `init`) |
| `<store>/sync.lock` | per-project lock (flock) |

`ccmem config show` prints the effective configuration, with secrets redacted.

## Routine

| Task | Command | Notes |
|---|---|---|
| Health | `ccmem status`, `ccmem doctor`, `ccmem verify` | read-only |
| Manual sync | `ccmem sync` | idempotent; also runs just-in-time before `search` / `context` |
| Scheduled maintenance | `ccmem maintenance` (run by launchd every 3 h) | sync, telemetry pruning (`storage.telemetry_retention_days`), and a report of records past retention (deletion stays manual via `purge --expired`); model jobs only if `encoding.enabled` and `budget.automation_enabled` |
| Rebuild index | `ccmem rebuild --dry-run`, then `ccmem rebuild` | builds a staged index, verifies it, then switches |
| Retention | `ccmem purge --expired --dry-run`, then `--yes` | irreversible |
| Project policy | `ccmem projects disable/enable/policy/remove` | `remove` keeps data |

## Integrations ([modifies settings])

Always review the dry-run output before installing.

- **Hooks**: `ccmem hooks install --scope user|project [--settings PATH] --dry-run`
  - The dry-run prints `before` / `after` and the backup path.
  - Install merges only CCMEM-owned entries; `uninstall` removes exact matches only.
  - Template: `integration/claude/hooks.settings.template.json`.
  - The `Interrupt` hook is added only when `claude --version` reports >= 2.1.335; otherwise it is omitted, with a note. The template was generated in a clean environment where the version could not be read, so it has no `Interrupt` entry.
- **Scheduler**: `ccmem scheduler install --dry-run`
  - Prints the plist. `--no-load` writes the plist without running `launchctl`.
  - Template: `integration/macos/dev.ccmem.maintenance.plist.template`.
  - The plist sets RunAtLoad and runs every 3 hours (StartCalendarInterval). It uses ProcessType Background, LowPriorityIO and Nice 10, and has no KeepAlive.
- **Uninstall**: `ccmem uninstall --dry-run`, then `ccmem uninstall`. This removes hooks and the LaunchAgent; captured data is not deleted.

## Approving the real provider (Haiku via `claude -p`) — [may use model]

The `claude_cli` adapter is **implemented but NOT RUN** in this environment. Its arguments (`src/provider.rs::claude_args`) follow the documented headless mode:

```
claude -p --model <alias> --max-turns 1 --output-format json --no-session-persistence \
  --tools "" --strict-mcp-config --mcp-config '{"mcpServers":{}}' --disable-slash-commands
```

The prompt is sent on stdin. The child gets `CCMEM_INTERNAL_WORKER=1`, so its hooks no-op and it cannot start nested jobs.

### Before enabling

1. Run `claude --help` and confirm that each flag above exists in your installed version. If one does not, do not enable the route; record the difference.
2. Confirm the enterprise-approved route and model, and record who approved them and when.
3. Set `[provider] kind="claude_cli"`, `claude_path` (absolute), `route_approved=true`, `approved_by`, `approved_at`, `allowed_models=["haiku"]`, and `expected_model_family="haiku"`.
4. Set `[budget] automation_enabled=true`, then run `ccmem budget set --scope global --model haiku --input-tokens N --output-tokens M --max-jobs J --basis "..."`.
   - Optionally also set a `--scope project` allowance.
5. Smoke test on a **synthetic** project only: `ccmem jobs enqueue --type encode`, then `ccmem jobs run --max-jobs 1`.
6. Check:
   - `ccmem jobs status` shows the observed model and usage
   - `ccmem budget status` shows the reservation settled
   - `ccmem memory diff <gen>` shows the staged items with evidence
   - no new line in `<home>/mock_provider_calls.jsonl`, which confirms the mock was not used

### Turning it off

- `ccmem budget pause`, or
- set `budget.automation_enabled=false`, or
- set `provider.kind="none"`.

### Uncertain calls

When a call timed out, or its output could not be attributed, the job is recorded as `uncertain` and is never retried automatically. Inspect it, then run `ccmem jobs resolve <job-id> --action retry|fail|cancel --reason "..."`. A retry creates a new budget reservation, and the earlier uncertain reservation stays counted.

## Manual smoke checklist (real environment) — NOT RUN

Use a disposable synthetic test directory, run each step only with explicit approval, and record pass, fail or not-run for each.

1. [ ] `claude --version` and `claude --help`: record the version and the hook events and flags actually available.
2. [ ] Enroll the test directory. Run `hooks install --scope project --dry-run`, review it, then install.
3. [ ] Start `claude` in the test directory with a harmless prompt. Confirm SessionStart bootstrap appears, then `ccmem status` shows events.
4. [ ] Try resume, `/compact`, Ctrl+C and closing the terminal. Then `ccmem search <term from the prompt>` without waiting: the tail should be present (JIT sync).
5. [ ] Compare the transcript bytes with `ccmem read --event <id> --raw`.
6. [ ] Run `scheduler install --dry-run`, then `scheduler install`. Check with `launchctl print gui/$UID/dev.ccmem.maintenance`, then `ccmem stats` for the sync_runs written by the scheduler. Finally `scheduler uninstall`.
7. [ ] Run `ccmem dashboard`: open the URL, view each page, confirm it stops after idle.
8. [ ] Test `/recall` (copy `integration/claude/skills/recall/`) and confirm Claude invokes `ccmem search` / `read`.
9. [ ] Only after provider and budget approval: run the real Haiku smoke test above on synthetic content, then record the model and usage.
10. [ ] Uninstall the test hooks and LaunchAgent, and confirm `~/.claude/settings.json` matches the pre-install backup apart from the CCMEM entries.

## Troubleshooting

| Symptom | Check |
|---|---|
| exit 6 `conflict` on sync | another sync holds `sync.lock`; hooks give up within `hook_time_budget_ms` and retry later |
| `doctor`: claude not found | `claude` not on the PATH that the hooks/launchd environment sees; set an absolute path |
| Snapshot `unavailable` (exit 7) | the covered data was purged or rebuilt; create a new snapshot |
| Export refused (exit 4) | output path is inside the CCMEM data root or a Claude source directory (it would be re-ingested); use a private directory. An existing output path gives exit 6 (no overwrite) |
