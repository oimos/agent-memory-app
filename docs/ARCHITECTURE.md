# Architecture

This document describes the system as implemented. It does not cover planned features. Decisions are recorded in [DECISIONS.md](DECISIONS.md).

## Components

```mermaid
flowchart LR
  subgraph Claude Code
    T[(transcripts<br/>~/.claude/projects/**.jsonl)]
    H[hooks: SessionStart / UserPromptSubmit /<br/>Stop / StopFailure / PreCompact / SessionEnd]
  end
  subgraph ccmem binary - short-lived processes only
    HK[hooks.rs<br/>fail-open, bounded]
    SY[collector.rs + source.rs<br/>discovery, checkpoints, tail reads]
    IDX[index.rs<br/>events → search_docs → FTS word + trigram]
    RET[retrieval.rs / context.rs<br/>search · read · context]
    JOB[jobs.rs + provider.rs + budget.rs<br/>encode / consolidate, staged]
    MEM[memory.rs<br/>generations, activate, rollback]
    RP[snapshot · replay · compare · evaluate · candidate]
    DB[dashboard.rs / report.rs / export.rs]
  end
  LA[launchd LaunchAgent<br/>every 3h: ccmem maintenance]
  REG[(registry.sqlite3)]
  BUD[(budget.sqlite3)]
  P[(per-project memory.sqlite3<br/>L2 raw · L1 events/index · L0 items)]

  H --> HK --> SY
  LA --> SY
  RET -- just-in-time sync --> SY
  T --> SY --> P
  SY --> IDX --> P
  RET --> P
  JOB --> P
  JOB --> BUD
  MEM --> P
  RP --> P
  DB --> P
  SY --> REG
```

- No component stays resident. The dashboard runs only while the user keeps it open, and stops after 15 minutes idle.
- Hooks and maintenance acquire the per-project `sync.lock`. They give up within their time budget instead of blocking Claude Code.

## Memory layers

| Layer | Content | Where | Mutated by |
|---|---|---|---|
| L2 | Raw transcript records (exact bytes, offsets, generation, digest) | `raw_records`, `sources`, `source_generations`, `source_gaps` | sync/import only; purge deletes |
| L1 | Normalized events, tool uses, search docs, FTS word + trigram indexes | `events`, `tool_uses`, `search_docs`, `docs_fts`, `docs_tri` | sync, rebuild |
| L0 | Derived memory items, summaries, working sets, each with evidence links | `derived_generations`, `memory_items`, `summaries`, `working_sets`, `evidence_links` | staged model jobs + explicit activation |

## Capture and recovery path

```mermaid
sequenceDiagram
  participant CC as Claude Code
  participant HK as ccmem hook
  participant SY as sync (collector)
  participant DB as memory.sqlite3
  CC->>HK: hook JSON on stdin (SessionStart, Stop, ...)
  HK->>HK: resolve project (enrolled? policy?) — unenrolled → no output
  HK->>SY: bounded sync (hook_time_budget_ms)
  SY->>DB: BEGIN; append complete lines after checkpoint; COMMIT checkpoint+rows atomically
  Note over SY: partial last line is deferred, malformed lines are preserved and reported,<br/>truncation/replacement opens a new source generation
  HK-->>CC: SessionStart only: bounded bootstrap (additionalContext); others silent
```

Recovery from a killed terminal does not wait for the scheduler. The next `search`, `context` or SessionStart runs a just-in-time sync first, which picks up the persisted tail.

## Retrieval

```mermaid
flowchart TD
  Q[query] --> S{strategy}
  S -->|word-v1| W[FTS5 unicode61]
  S -->|trigram-v1| G[FTS5 trigram]
  S -->|hybrid-v1| F[RRF fusion of word + trigram + identifier + coverage]
  S -->|hybrid-recency-v1| FR[RRF + recency prior]
  S -->|hybrid-evidence-v1 default| FE[hybrid-v1 candidates → evidence-class weights → near-duplicate collapse]
  W & G & F & FR & FE --> B[bounded results: snippet, event id, session, ts<br/>max_return_bytes / max-tokens / cursor]
  B --> R[ccmem read --event: bounded evidence window]
```

- The strategy is chosen in this order: the explicit `--strategy` flag, then `project_settings.retrieval.strategy` (written only by an activated candidate), then `config.retrieval.strategy`.
- Every operation is recorded in `retrieval_ops` / `retrieval_hits`, with query text stored only when `telemetry.capture_query_text` is on. This data feeds the dashboard, export and candidate proposals.

## Model jobs (off by default)

```mermaid
flowchart LR
  E[jobs enqueue] --> Q[(jobs)] --> R[jobs run / maintenance]
  R --> G1{provider.kind != none<br/>route_approved<br/>allowed model}
  G1 -->|no| X1[exit 4 policy_blocked]
  G1 --> G2{budget.automation_enabled<br/>allowance + reservation}
  G2 -->|no| X2[exit 5 / job budget_blocked]
  G2 --> P[provider: mock or claude -p<br/>evidence masked, bounded input]
  P --> V[validate JSON + evidence IDs]
  V -->|invalid| I[job invalid_output, nothing staged]
  V --> ST[staged generation] --> A[memory activate --reason] --> L[active pointer]
  L --> RB[memory rollback]
```

- If a paid call ends in an uncertain state, its result is recorded as `uncertain` and the call is never rerun automatically (`jobs resolve`).
- A recursion guard prevents model jobs from running inside a CCMEM-spawned worker.

## Evaluation loop

`snapshot create` → `dataset validate` → `replay` (one run per strategy) → `compare` → `candidate propose` → `candidate activate --reason` → (`candidate rollback`).

- Replay reads only the frozen snapshot and makes no model or network calls.
- `evaluate` is the optional task-level harness. It is gated separately from replay, and its tests use only the mock provider.
- Details are in [EVALUATION.md](EVALUATION.md).

## Source layout

| Area | Files |
|---|---|
| CLI / dispatch | `src/main.rs`, `src/cli.rs`, `src/app.rs`, `src/error.rs` |
| Registry, policy, paths | `src/registry.rs`, `src/config.rs`, `src/util.rs`, `src/lock.rs` |
| Capture | `src/source.rs`, `src/collector.rs`, `src/hooks.rs`, `src/scheduler.rs` |
| Store / index | `src/store.rs`, `src/schema.rs`, `migrations/*.sql`, `src/index.rs` |
| Retrieval | `src/retrieval.rs`, `src/context.rs` |
| Telemetry / UI / export | `src/analytics.rs`, `src/aggregates.rs`, `src/dashboard.rs`, `src/report.rs`, `src/export.rs`, `src/assets.rs`, `ui-fallback/` |
| Model jobs | `src/jobs.rs`, `src/provider.rs`, `src/budget.rs`, `src/memory.rs`, `prompts/` |
| Evaluation | `src/dataset.rs`, `src/replay.rs`, `src/compare.rs`, `src/evaluate.rs`, `src/candidate.rs` |
| Fixtures | `src/fixtures.rs`, `datasets/synthetic-v1/` |
