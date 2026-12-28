# Evaluation

Replay (`ccmem replay`) evaluates retrieval deterministically with **no model and no network**. Task evaluation (`ccmem evaluate`) is an optional harness that does call a provider. It is gated separately and is mock-only in tests.

## Dataset format

A dataset is either a directory containing `manifest.json` + `cases.jsonl`, or an ad-hoc `.jsonl` file (validated, but unsealed). The bundled example is `datasets/synthetic-v1/` (26 synthetic cases, labels for `ccmem fixture generate --eval` project A).

**manifest.json**
- Fields: `schema_version`, `dataset_id`, `version`, `project_id`, `created_at`, `cases_file`, `cases_digest` (sha256 of the cases file), `case_count`, `label_source`, `sensitivity`, `description`, `limitations`.
- To seal: `ccmem dataset seal --dataset DIR`. Re-sealing a changed file requires `--force`.

**cases.jsonl** — one case per line:

| Field | Meaning |
|---|---|
| `case_id`, `split` (`train` / `dev` / `held_out`), `project_id`, `as_of`, `query`, `task_type` | required |
| `relevant_groups` | list of groups; every group is required, and the locators inside a group are alternatives. A locator is an event ID or a `record_uuid` |
| `relevant_event_ids` | shorthand: each locator is its own group |
| `answerable` (default true), `expected_abstention` | unanswerable cases expect no hits and an abstaining answer |
| `expected_identifiers` | exact substrings a correct task answer must contain |
| `required_facts` | human-rubric facts (counted, not auto-graded) |
| `forbidden_facts` | case-insensitive substrings an answer must not assert |
| `forbidden_records` | locators that must not be returned (e.g. a later correction after `as_of`) |
| `forbidden_substrings` | substrings whose presence in returned text indicates a leak (e.g. a decoy project marker) |
| `critical`, `weight`, `language`, `label_source`, `notes` | optional |

`ccmem dataset validate --dataset PATH [--snapshot ID]` checks the following.

| Kind | Codes |
|---|---|
| Static checks (problems → exit 2) | `schema`, `duplicate_id`, `empty`, `abstention` (answerable / abstention mismatch), `split_leakage` (same query in different splits), `project_scope`, `digest_mismatch`, `manifest_schema` |
| Corpus-aware checks | `future_evidence` (label evidence after `as_of`), `unavailable` (purged or never captured), `missing_ts` |
| Warnings | `ambiguous_locator`, `unsealed` |

## Snapshots

- `ccmem snapshot create` freezes the current corpus as: an event rowid cutoff, a corpus digest, an index digest and a memory-items digest. It is idempotent for an unchanged corpus.
- Replay recomputes the digest. If covered data was purged or rebuilt, the snapshot is `unavailable` and replay exits 7 without writing output.

## Replay

```
ccmem replay --dataset D --snapshot S --strategy word-v1|trigram-v1|hybrid-v1|hybrid-recency-v1|hybrid-evidence-v1 [--k 5] --out DIR
```

- Each case's search is restricted to events at or before both the snapshot cutoff and the case `as_of`.
- Replay writes nothing to the store (no retrieval_ops, jobs or index changes).
- Output: `run_manifest.json` (kind, dataset digest, snapshot digests, strategy, k, `ranking_digest`), `case_results.jsonl` (IDs and scores, never query text), `metrics.json` and `report.md`. The run is also recorded in `eval_runs`, which appears in the dashboard Evaluation page, `ccmem report` and `export` (`evaluation_results.jsonl`).

Each metric is `{value, denominator}` and is reported for `overall`, per `split:*` and per `task_type:*`.

| Metric | Definition (answerable cases unless noted) |
|---|---|
| `hit_at_k` | at least one required group is satisfied in the top k |
| `recall_at_k` | fraction of required groups satisfied |
| `weighted_recall_at_k` | recall weighted by case `weight` |
| `all_required_at_k` | every group satisfied |
| `precision_at_k` | relevant returned / returned |
| `mrr_at_k` | reciprocal rank of the first relevant result |
| `critical_hit_at_k` | `hit_at_k` over `critical` cases |
| `unanswerable_returned_any_rate` | unanswerable cases that returned any result (lower is better) |
| `zero_result_rate`, `fewer_than_k_rate` | over all cases |
| `mean_returned_bytes`, `mean_returned_tokens_est` | output size |
| `future_leaks`, `forbidden_hits` | results after `as_of` / forbidden locators or substrings (must be 0) |
| `latency_p50_ms`, `latency_p95_ms` | wall time per case (excluded from determinism checks) |
| `cases_total`, `cases_unavailable`, `cases_error` | counts |

## Compare

```
ccmem compare --baseline DIR --candidate DIR [--out DIR] [--allow-incompatible]
```

- Two runs are **compatible** only if they share the same kind, dataset digest, snapshot corpus digest, cutoff and k.
  - Evaluate runs must additionally match on requested model, provider, retrieval token budget, max output tokens and prompt version.
  - An incompatible pair exits 8. With `--allow-incompatible`, compare writes a report labelled INCOMPARABLE.
- Run files are re-hashed, so a tampered `metrics.json` gives exit 7.
- Output: per-metric deltas, case-level wins / regressions / same, `compare.json` and `compare.md`.
- The verdict is always `review_required`. Compare gates are review aids and never activate anything.

Replay gates:
- `no_future_or_forbidden_leaks`
- `no_lost_critical_exact_retrieval`
- `hit_not_worse`
- `recall_not_worse`
- `hit_or_recall_improved`
- `latency_regression_within` (`evaluation.gate_max_latency_regression_pct`, default 50)
- `result_size_regression_within` (`gate_max_bytes_regression_pct`, default 25)

Evaluate gates:
- `no_lost_critical_cases`
- `pass_rate_not_worse`
- `citation_validity_not_worse`
- `pass_rate_improved`

## Task evaluation (optional, [may use model])

```
ccmem evaluate --dataset D --snapshot S --mode none|raw_fts|layered [--k 5] [--max-cases N] [--dry-run] --out DIR
```

### Gates

- `evaluation.enabled = true` is required; otherwise the command exits 4 without calling a provider.
- The provider gates and a budget allowance are required. Without an allowance, every case is recorded as `budget_blocked`.
- With `provider.kind="claude_cli"`, `evaluation.live_model_enabled = true` is also required.
- `--dry-run` prints the plan (case count, estimated tokens, gate state) and never calls a provider.

### Modes

All three modes use the same retrieval token budget.

| Mode | Context given to the model |
|---|---|
| `none` | no context (lower bound) |
| `raw_fts` | top-k events from the frozen snapshot |
| `layered` | active L0 items with evidence, plus events |

Evidence text is sanitized and secret-masked before it is sent. The model must answer in JSON with cited evidence IDs, or abstain.

### Grading (deterministic)

- **Answerable case passes** when all of these hold: it did not abstain, no `forbidden_facts` appear, every citation was among the supplied IDs, and every `expected_identifiers` entry is present. If there are no identifiers, at least one required group must be cited instead.
- **Unanswerable case passes** when the model abstained with no forbidden facts and no invalid citations.

### Metrics

- Counts: `cases_ok`, `invalid_output`, `error`, `uncertain`, `budget_blocked`, `not_run`, `unavailable`
- Rates: `pass_rate`, `answerable_pass_rate`, `abstention_correct_rate`
- Evidence: `citation_validity`, `evidence_precision`, `evidence_coverage`, `context_coverage`
- Cost and time: `mean_context_tokens`, `usage_input_tokens`, `usage_output_tokens`, `usage_unknown_cases`, `wall_p50_ms`

Answers are not stored; only the grades and cited IDs are. `--max-cases` and `evaluation.max_cases` cap the run, and the remaining cases are recorded as `not_run`.

## Candidates

`ccmem candidate propose [--min-repeats N] [--from-compare DIR]` derives proposals using rules only (default N = 3, minimum 2):

| Kind | Trigger | Effect when activated |
|---|---|---|
| `advice` | the same zero-result query hash repeated ≥ N times | none; it cannot be activated |
| `memory_pin` | an event read with `ccmem read` ≥ N times that is linked to an unpinned current item in the active generation | `memory_items.pinned = 1` |
| `setting` | `--from-compare`: a compatible replay compare of two different strategies where `hit_or_recall_improved` passed (any failed gate is listed in the candidate's risk field) | `project_settings.retrieval.strategy` |

- `candidate activate <id> --reason ...` records `change_log` and a rollback pointer, plus `eval_refs` to the compare that justified it.
- `candidate rollback <id> --reason ...` restores the previous value.
- Config files are never edited.

## Measured results on the bundled fixture (k=5, actual runs)

| Strategy | hit@5 | recall@5 | MRR@5 | zero_result_rate |
|---|---|---|---|---|
| word-v1 | 0.696 | 0.674 | 0.645 | 0.385 |
| hybrid-v1 | 0.826 | 0.804 | 0.710 | 0.269 |
| trigram-v1 | 0.826 | — | 0.739 | — |

- word-v1 → hybrid-v1 compare: 3 wins, 1 regression, 22 same; all gates passed.
- `future_leaks` and `forbidden_hits` were 0 in all runs.
- Mock evaluation (26 cases): `none` pass_rate 0.115; `raw_fts` and `layered` both 0.538. Layered equals raw_fts because no L0 items were active; citation_validity was 1.0.
- The mock provider answers deterministically from the supplied evidence. Its scores test the harness; they say nothing about model quality.
- Observation: natural-language Japanese questions (e.g. 「監査ログは何日保持しますか」) often return zero results under all strategies. This is a retrieval improvement opportunity and has not been addressed.
