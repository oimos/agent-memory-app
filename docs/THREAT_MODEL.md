# Threat model

## Scope

- **Assets**: captured transcripts (L2/L1), derived memory (L0), telemetry, exports, configuration, the budget ledger.
- **Trust boundary**: the local macOS user account. CCMEM does not defend against an attacker running code as the same user, nor against root.

## Threats and mitigations (as implemented)

| Threat | Mitigation | Test evidence |
|---|---|---|
| Collecting unrelated or company projects by accident | Default deny: only explicitly enrolled canonical roots are captured. No backfill unless `import --yes`. Disabled projects are skipped. | p1_01, p1_02, p1_03 |
| Cross-project leakage | One DB per project; a query opens only the selected project's DB; IDs are namespaced; cross-project reads need policy | p1_03_isolation, p2_02_dashboard_api_scoping_pagination_and_errors |
| Path traversal / symlink tricks | Canonicalization, boundary checks for nested roots, `O_NOFOLLOW`, refusal of symlinked store/output paths | p1_01, p1_02 |
| Hooks breaking Claude Code | Fail-open, time budget, no model calls, silent for unenrolled projects | p1_09_hooks |
| Editing managed or unrelated Claude settings | The installer merges only CCMEM-owned entries, keeps everything else, refuses managed-settings paths, and supports dry-run and backup | p1_09b_hooks_installer |
| Dashboard exposure | Binds to loopback only; one-time login code → HttpOnly SameSite=Strict cookie; Host/Origin checks; CSP; HTML escaping; no external assets; idle timeout | p2_01_dashboard_auth_host_origin_headers, p2_03_dashboard_idle_timeout_and_sigint |
| Secrets in exports | Safe export profiles allowlist fields; sentinel tests cover paths, queries, config and feedback; query text is opt-in and double-gated | p2_06_privacy_sentinels_and_query_text_gate, p2_05_export_bundle_integrity |
| Secrets sent to a model | `provider::mask_secrets` masks secret-like tokens in encode and evaluate evidence; `looks_secret` rejects derived items that contain secrets | unit `mask_secrets_masks_tokens_only`, p3_02 |
| Prompt injection inside captured history | Retrieved text is labelled as untrusted evidence. Model output is accepted only as schema-valid JSON whose evidence IDs exist, and is staged rather than activated automatically. | p3_02, dataset cases `inj-001/002` |
| Unbounded paid usage | Provider `none` by default, route approval with approver and date, allowed models, budget allowance + reservation, uncertain calls are not retried, recursion guard | p3_04, p3_05, p4_04 |
| Silent data resurrection after purge | Purge logs digests. Rebuild and replay do not restore purged rows, and snapshots that covered purged data become unavailable. | p3_06, p4_02 |
| Local file permissions | Files are created 0600 and directories 0700 | p1_10_scheduler (plist mode), p2_04_static_report (report 0600) |

## Known limitations (accepted for v1)

- **L2/L1 keep raw content.** Secrets that appear in a transcript are stored in the local DB as captured. Masking applies only to data that leaves the DB for a provider, and to derived items and exports.
- **Secret detection is pattern-based** (a fixed substring list in `provider::looks_secret`: `sk-`, `AKIA`, `-----BEGIN`, `ghp_`, `xoxb-`, `xoxp-`, `password=`, `api_key=`, `secret=`, `bearer `, …; no entropy check). It misses other formats, and it over-matches some harmless strings (e.g. `task-1` contains `sk-`).
- **Encryption at rest is not implemented.** CCMEM relies on FileVault and the user's account permissions.
- **Purge is not forensic deletion.** Rows are deleted logically. SQLite free pages, the WAL, filesystem snapshots and Time Machine may keep copies. CCMEM does not run `VACUUM` automatically; run `sqlite3 <store>/memory.sqlite3 'VACUUM'` manually if needed.
- **The dashboard login URL** is shown on the terminal. Anyone who can read the terminal before first use could use the code once.
- **The real `claude_cli` provider is unverified.** Its flags come from documentation and it has not been run in this environment (see OPERATIONS.md).
- **Coverage is not complete.** Capture covers transcripts that Claude Code writes to disk. Content that was never persisted (for example, a crash before the write) cannot be recovered, and usage/quota accounting is observational, not authoritative.
