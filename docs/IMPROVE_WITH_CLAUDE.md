# Improving CCMEM with Claude (safe bundle analysis)

## 1. Produce a safe bundle (no model call)

```bash
ccmem export --profile improvement --days 30 --out ~/private-reports/ccmem-improvement --dry-run   # counts only
ccmem export --profile improvement --days 30 --out ~/private-reports/ccmem-improvement
```

**Bundle contents**

| File | What it holds |
|---|---|
| `manifest.json` | file list with sha256 and row counts, schema IDs, window, config hash, privacy flags |
| `summary.md` | deterministic, compact overview: top issues, definitions, missing data, file map |
| `metrics.json`, `system_health.json`, `token_usage.json`, `cache_usage.json`, `memory_inventory.json`, `config_snapshot.json` | aggregates |
| `retrieval_traces.jsonl`, `feedback.jsonl`, `changes.jsonl`, `evaluation_results.jsonl` | row-level data, IDs and hashes only |
| `replay_dataset.jsonl` | `--profile replay` only |
| `schemas/` | copies of the JSON Schemas the files were validated against |

**What is excluded**
- The bundle contains no raw transcripts, file paths or secrets. Query text appears only with `--include-query-text` and `export.allow_query_text = true`.
- Schemas: `schemas/export/*.schema.json` in this repository.
- `ccmem export` validates the bundle before it is atomically renamed into place.

## 2. Analysis prompt

Open Claude Code in the bundle directory (not in the project), then paste:

> Analyze this safe CCMEM improvement bundle. Read manifest and summary first. Use deterministic aggregation for large JSONL files. Separate observed facts, hypotheses, unknowns and privacy limitations. Identify the top retrieval, resource and token bottlenecks. Propose small candidate changes to ranking, cache admission, chunking, sync or job scheduling. For each specify metric, test, expected trade-off, risk and rollback. Do not read/export raw logs or call a model outside the approved policy. Run replay on a frozen labeled dataset before proposing activation. Do not edit live settings or activate a candidate without user approval.

Practical hints for the reviewer:
- Start with `summary.md` and `metrics.json`. Use `jq` for JSONL, for example `jq -s 'map(select(.operation=="search")) | group_by(.strategy) | map({strategy: .[0].strategy, n: length, zero: (map(select(.result_count == 0)) | length)})' retrieval_traces.jsonl`. Do not load whole files into context.
- `retrieval_traces.jsonl` rows carry `query_hash`, not query text. Repeated zero-result hashes point to vocabulary mismatch.

## 3. Validate any proposal offline (no model call)

```bash
ccmem snapshot create
ccmem replay --dataset datasets/synthetic-v1 --snapshot <id> --strategy hybrid-v1  --out runs/base
ccmem replay --dataset datasets/synthetic-v1 --snapshot <id> --strategy trigram-v1 --out runs/cand
ccmem compare --baseline runs/base --candidate runs/cand --out runs/cmp
ccmem candidate propose --from-compare runs/cmp
ccmem candidate show <candidate-id>
ccmem candidate activate <candidate-id> --reason "<why>"    # explicit, audited, reversible
ccmem candidate rollback <candidate-id> --reason "<why>"
```

- Code-level proposals (ranking or chunking changes) need a code change plus a new strategy name. Re-run the same replay and compare to measure them.
- Nothing in this workflow edits `config.toml` or Claude settings.
