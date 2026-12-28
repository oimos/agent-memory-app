# Acceptance matrix

## Status legend

| Status | Meaning |
|---|---|
| DONE | implemented and verified by automated tests |
| MOCK | implemented and tested with the mock provider only |
| PARTIAL | partly implemented; the reason is given |
| NOT RUN | needs the real environment or human approval; steps are in OPERATIONS.md |

Tests run with `cargo test` and live in `tests/phase1.rs`–`tests/phase4.rs` plus unit tests in `src/`. Test names use their own numbering.

## Phase 1–4

| ID | Status | Evidence | Notes |
|---|---|---|---|
| P1-01 | DONE | p1_01_init_and_default_deny | explicit `--store`; `--retention-days` default 90 is recorded; idempotent |
| P1-02 | DONE | p1_03_isolation, p1_01_init_and_default_deny | nested roots, symlink/traversal, ID isolation, worktree conflict |
| P1-03 | DONE | p1_02_floor_and_import | enrollment floor, preview/apply, idempotent |
| P1-04 | DONE | p1_06_incremental_partial_rewrite, collector unit tests | byte round trip, partial line deferred, malformed preserved |
| P1-05 | DONE | p1_07_crash_failpoints, p1_08_concurrency, p1_06 | failpoints before/after commit, truncation/replacement, simulated I/O error |
| P1-06 | DONE | p1_09_hooks | fixture schemas only; real Claude hook payloads NOT RUN |
| P1-07 | DONE | p1_09b_hooks_installer, p1_10_scheduler | fake `launchctl`; `plutil -lint` OK on template (manual) |
| P1-08 | DONE | p1_06_incremental_partial_rewrite | JIT sync before search without scheduler |
| P1-09 | DONE | p1_04_search_inputs, p1_05_bounded_output | Japanese/trigram/identifiers/FTS escaping/filters/cursor |
| P1-10 | DONE | p1_05_bounded_output, p1_09_hooks, p1_11_ops | `/recall` template in `integration/claude/skills/recall/` (not tested inside Claude) |
| P1-11 | DONE | p1_11_ops, p1_12_analytics | hit/read/feedback/unknown separated; null ≠ 0 |
| P2-01 | PARTIAL | p2_01, p2_02 (all sections on the fixture DB), embedded `ui-fallback/` | the dashboard is a dependency-free embedded bundle, not a React/Vite build (DECISIONS #9). Pages/filters/empty/error states are covered; there are no browser-level UI tests |
| P2-02 | DONE | p2_01_dashboard_auth_host_origin_headers, p2_02_dashboard_api_scoping_pagination_and_errors | loopback, one-time code → cookie, Host/Origin, CSP, escaping, pagination, no external assets |
| P2-03 | DONE | p2_03_dashboard_idle_timeout_and_sigint, p2_04_static_report | no sync or model call on display |
| P2-04 | DONE | p2_05_export_bundle_integrity | manifest hashes, schema validation, counts, atomic rename |
| P2-05 | DONE | p2_06_privacy_sentinels_and_query_text_gate | sentinels in paths, logs, queries, config, feedback |
| P3-01 | MOCK | p3_01_encode_stage_review_activate_working_set | |
| P3-02 | MOCK | p3_02_gates_idempotency_invalid_outputs | |
| P3-03 | MOCK | p3_03_consolidation_supersession_and_conflict | |
| P3-04 | MOCK | p3_04_budget_gates_and_isolation, p3_04b_period_rollover_and_max_jobs | real `claude_cli` adapter NOT RUN |
| P3-05 | MOCK | p3_05_crash_recovery_and_retry_bounds | |
| P3-06 | DONE | p3_06_rebuild_versioning_rollback_purge | |
| P4-01 | DONE | p4_01_dataset_validation | future evidence, split leakage, schema, abstention, digest, reseal |
| P4-02 | DONE | p4_02_deterministic_replay_no_mutation_and_snapshot_integrity | identical ranking digest, no store mutation, 0 provider calls, purge → snapshot unavailable. hand-computed metrics: unit test `replay::tests::aggregate_hand_computed`; the fixture numbers below come from real runs |
| P4-03 | DONE | p4_03_compare_gates_incompatibility_and_reporting | compatible/incompatible, tampering → 7, case deltas, export and static report list runs. The dashboard Evaluation page uses the same aggregate: its API shape is tested in p2_02, but run content is not asserted there |
| P4-04 | MOCK | p4_04_task_evaluation_gates_budget_and_failure_modes | none/raw_fts/layered; invalid_json/error/uncertain/model_mismatch/bad_evidence; budget_blocked; not_run |
| P4-05 | DONE | p4_05_candidates_activation_rollback_and_audit | advice not activatable, `--reason` required, setting and pin activation/rollback, change_log |

## Release (ALL)

| ID | Status | Evidence |
|---|---|---|
| ALL-01 | PARTIAL | `./scripts/build-release.sh`: `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked` and `cargo build --release --locked` all pass. Frontend lint/typecheck/tests/build: not applicable, because there is no frontend toolchain (DECISIONS #9) |
| ALL-02 | DONE | `./scripts/demo.sh` runs end to end in a temporary HOME with synthetic data. `docs/CLI_REFERENCE.md` is generated from the actual `--help`. README commands were checked against `--help` |
| ALL-03 | NOT RUN | real-environment smoke checklist: OPERATIONS.md §Manual smoke checklist. No claim of complete log coverage or authoritative quota accounting is made (THREAT_MODEL.md) |

## NOT RUN (needs the real environment or approval)

- Live hooks in a real Claude Code session: startup / resume / compact / Interrupt / Ctrl+C / terminal close.
- Real LaunchAgent install and launchd-triggered maintenance.
- The real Haiku route via `claude -p`: flags are unverified, and no paid calls were made (0 real model calls).
- `/recall` skill discovery inside Claude Code.
- Browser rendering of the dashboard: the HTTP API, HTML and headers are tested, but no browser was driven.

## Measured fixture results (actual runs, macOS 15.8.4 arm64)

**Benchmark**: release build, `scripts/bench.sh`, 100 sessions × 100 records.

| Operation | Wall time | Peak RSS |
|---|---|---|
| initial sync | 0.62–0.66 s | ~18 MiB |
| no-op sync | 0.02–0.03 s | 11.6–14 MiB |
| search | 0.02–0.04 s | 9–11 MiB |
| hook SessionStart | 0.04 s | 14.7 MiB |
| hook UserPromptSubmit | 0.03 s | 8.3 MiB |
| hook Stop | 0.05 s | 17 MiB |

- Store: 21 MB. Binary: 7.5 MiB.
- Replay and evaluation numbers: [EVALUATION.md](EVALUATION.md#measured-results-on-the-bundled-fixture-k5-actual-runs).
