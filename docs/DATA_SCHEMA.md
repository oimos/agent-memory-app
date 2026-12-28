# Data schema

Generated from `migrations/*.sql`, `src/registry.rs` and `src/budget.rs` (column names only; see the SQL for types, constraints and indexes). Schema version is tracked in `project_meta` and migrations are applied in order; a store newer than the binary is refused (exit 8).

## Per-project store `memory.sqlite3` — `migrations/0001_core.sql`

| Table | Columns |
|---|---|
| `project_meta` | key, value |
| `sessions` | session_id, adapter, first_seen, last_activity, started_at, ended_at, model, state, coverage, last_prompt_id, bootstrap_injections |
| `sources` | source_id, session_id, path, adapter, generation, dev, ino, observed_size, committed_offset, prefix_fp, tail_fp, coverage_state, capture_floor, discovered_at, discovered_via, last_sync, last_error, partial_tail_bytes, floor_reached |
| `source_generations` | source_id, generation, started_at, reason, prev_committed_offset |
| `source_gaps` | gap_id, source_id, generation, byte_start, byte_end, kind, detail, detected_at, resolved |
| `raw_records` | id, record_id, source_id, generation, byte_start, byte_end, raw_bytes, hash, line_ending, parse_state, record_ts, captured_at |
| `hook_observations` | observation_id, session_id, prompt_id, hook_name, hook_source, observed_at, payload, payload_policy, linkage, confidence, dedup_key |
| `events` | id, event_id, raw_record_id, observation_id, session_id, source_id, seq, ts, role, kind, text, text_chars, text_truncated, tool_name, model, record_uuid, parent_uuid, flags, content_hash, internal |
| `tool_uses` | tool_use_id, event_id, tool_name, is_ccmem |
| `search_docs` | id, doc_id, event_id, summary_id, kind, ts, chunk, char_start, char_end, text, excluded |
| `docs_fts` (fts5) | text |
| `docs_tri` (fts5) | text |
| `index_pending` | id, ref_kind, ref_id, attempts, state, last_error, created_at |
| `topics` | name, aliases, created_at |

## Per-project store `memory.sqlite3` — `migrations/0002_telemetry.sql`

| Table | Columns |
|---|---|
| `sync_runs` | run_id, trigger, started_at, ended_at, sources_scanned, records_captured, bytes_captured, malformed, duplicates_skipped, pre_enrollment_skipped, partial_tails, rewrites_detected, missing_sources, errors, error_class, freshness, wall_ms, user_cpu_ms, sys_cpu_ms, peak_rss_bytes, lock_wait_ms |
| `resource_samples` | sample_id, command, ts, wall_ms, user_cpu_ms, sys_cpu_ms, peak_rss_bytes, platform, measurement |
| `retrieval_ops` | op_id, trace_id, session_id, prompt_id, correlation, actor, command, strategy, index_generation, derived_generation, ts, query_hash, query_text, topic, filters, result_count, returned_bytes, estimated_tokens, truncated, freshness, elapsed_ms, status, error_class, outcome |
| `retrieval_hits` | op_id, rank, event_id, doc_id, item_id, hit_kind, score_method, score |
| `usage_observations` | obs_id, source, event_id, session_id, job_id, provider, model, request_key, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, estimated, raw_schema, dedup_confidence, ts |
| `feedback` | feedback_id, trace_id, op_id, rating, reason_category, reason_text, actor, ts |
| `injections` | id, session_id, ts, hook_source, mode, bytes, estimated_tokens, item_count |
| `change_log` | change_id, ts, kind, target, prior, new, reason, actor, evidence |
| `purge_log` | purge_id, ts, scope, counts, actor |
| `exports_log` | export_id, ts, profile, out_path, period_start, period_end, files |

## Per-project store `memory.sqlite3` — `migrations/0003_memory.sql`

| Table | Columns |
|---|---|
| `derived_generations` | generation_id, parent_id, kind, created_at, corpus_cutoff_rowid, corpus_digest, config_hash, prompt_versions, model, code_version, status, activated_at, manifest |
| `memory_items` | id, item_id, generation_id, kind, topic, statement, status, confidence, origin, effective_at, last_verified, expires_at, pinned, state, supersedes, conflicts, version, created_at, source_digest |
| `summaries` | id, summary_id, generation_id, session_id, text, time_start, time_end, source_digest, origin |
| `working_sets` | generation_id, topic, version, text, estimated_tokens, item_ids, built_at |
| `evidence_links` | generation_id, derived_kind, derived_id, event_id, relation, range_json |
| `item_access` | id, item_id, op_id, ts, kind |
| `jobs` | job_id, job_type, idempotency_key, state, input_digest, input_ranges, prior_generation, target_generation, lease_owner, lease_expires, attempts, max_attempts, next_eligible_at, reservation_id, provider, model, prompt_version, schema_version, est_input_tokens, paused, created_at, updated_at, result, last_error |
| `encode_cursor` | session_id, last_seq, last_job_id |
| `snapshots` | snapshot_id, created_at, cutoff_rowid, record_count, corpus_digest, generation_id, config, status, note |

## Per-project store `memory.sqlite3` — `migrations/0004_evaluation.sql`

| Table | Columns |
|---|---|
| `eval_runs` | run_id, kind, created_at, dataset_digest, dataset_id, snapshot_id, strategy, mode, k, metrics, manifest, status |
| `eval_cases` | run_id, case_id, split, task_type, result |
| `eval_results` | run_id, scope, metric, value, denominator |
| `candidates` | candidate_id, kind, created_at, signal, hypothesis, proposal, metric_target, risk, eval_refs, status, reviewer, decision_at, rollback_pointer, generation_id |
| `project_settings` | key, value, updated_at, change_id |

## Global registry `registry.sqlite3` — `src/registry.rs`

| Table | Columns |
|---|---|
| `projects` | project_id, name, alias, root, store, enrolled_at, mode, state, retention_days, policy |
| `extra_roots` | root, project_id, kind, added_at |
| `session_pins` | session_id, project_id, pinned_at, via |
| `known_files` | path, size, mtime_ns, session_id, owner, checked_at |
| `quarantine` | id, session_id, path, reason, at, resolved |

## Budget ledger `budget.sqlite3` — `src/budget.rs`

| Table | Columns |
|---|---|
| `allowances` | scope, period, model, input_limit, output_limit, cache_read_limit, cache_write_limit, max_jobs, paused, basis, set_by, set_at |
| `reservations` | reservation_id, job_id, project_id, model, period_key, reserved_input, reserved_output, actual_input, actual_output, actual_cache_read, actual_cache_write, usage_schema, resolved_model, state, created_at, settled_at, note |
## Notes

- `docs_fts` uses the `unicode61` tokenizer; `docs_tri` uses `trigram`. Both are external-content indexes over `search_docs`.
- Event IDs are deterministic (source path + record identity), so re-sync never duplicates rows.
- Derived rows (`memory_items`, `summaries`, `working_sets`) belong to a `derived_generations` row. Only the active generation is served by `context`.
- `change_log` is the audit trail for activations, rollbacks, settings changes and pins. `purge_log` records digests of purged data, never its content.
- Export formats are JSON Schemas in `schemas/export/`: manifest, aggregate, retrieval-trace, feedback, change, replay-query, evaluation-result (all `-v1`).
- Dataset format: see [EVALUATION.md](EVALUATION.md).
