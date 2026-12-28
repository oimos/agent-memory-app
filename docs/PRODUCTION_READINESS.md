# Production readiness — pilot findings, fixes and deployment procedure

Last updated 2026-12-28. Environment: Claude Code v2.1.358, pilot project `~/Dev/ccmem-pilot`
(project `3048b9dd-4bca-40f9-b6e1-ef1fb40e75dc`, store `~/.local/share/ccmem/Dev/ccmem-pilot`),
store schema 4 (no new migration), provider `none`, model automation off, hooks in
project-scope `.claude/settings.local.json` only.

## 0. Status

**Ready for trial operation (試験運用) on developer-owned, non-customer projects.**
**Not approved for customer production use.** Customer work needs a separate decision (§10.4).

- The four approved changes in §8 are applied to `ccmem-pilot` only:
  - the binary;
  - the rebuild;
  - the default strategy `hybrid-evidence-v1`;
  - the project-scope Interrupt hook.
- All deployment steps and smoke tests in §9 are PASS, including:
  - interactive Ctrl+C with the Interrupt hook firing;
  - a real terminal-window close.
- Final results, known limitations and unverified items are in §10.
- The local Git baseline ("v0.1.1 equivalent", §10.5) is committed. It is not pushed.

| Artifact | Identity |
|---|---|
| Installed `~/.local/bin/ccmem` (since 2026-12-28) | SHA-256 `702d4a038283d21d643a5a59c03f0571cf7b68a532acc91061642493754cee42`. `ccmem 0.1.0 (src aab5d7c12ccc613d, git none, release)`. doctor `build.executable_blake3` = `1a18ac8e62acb1b1`. Identical to `target/release/ccmem` (`cmp`). |
| Previous installed binary | SHA-256 `2703f6cc86dfe7acdbc89c03429bbcc6246f8e9cd17588d3349b877bfc23e82a`. `ccmem 0.1.0` with no build id; pre-fix behavior (§6). Backed up at `~/ccmem-backup-20261228/ccmem.2703f6cc`. |
| Committed baseline tree (§10.5) | src `b4f0f9e2db762135` (release SHA-256 `de59b28fe9f9c2c50016170aeb435c2ef7c2c05b659e3d5ad81c68590351cd17`, not installed). It differs from the installed `aab5d7c1` only by one test-comment line in `src/collector.rs`: a personal path was replaced. No behavior change; all 82 tests pass. |
| Earlier repo build `4744f90a…` | An intermediate build. Superseded; do not install. |

Any source edit changes `src` and the SHA-256, so rebuild and re-record them before installing.

## 1. Symptoms (live, 2026-12-28)

- Session A recorded a decision: the inventory system uses `price_cents_v3` after the DB
  migration, and legacy columns must not be aggregated. Session B searched first and got 0
  relevant hits.
- After capture, two events exist:
  - `evt-2662d941ff0feb320423` (original, 07:05:03.352Z)
  - `evt-d13c70893669318f655e` (restatement, 07:12:48.880Z)
- With hybrid-v1, `--limit 20 --max-tokens 6000`, the original ranked **#9**. Ahead of it were:
  system recaps, an assistant answer produced after retrieval, an acknowledgment, the user's
  second decision, a ccmem tool result, an earlier failed answer, and a compound ccmem Bash
  command. The default bounded search (top 4–5) did not return it.
- Other live observations:
  - doctor reported "Claude CLI not found".
  - The Interrupt hook was not installed.
  - Two `pre_enrollment` gaps covered bytes 0–438.

## 2. Verified root causes

| # | Area | Defect (verified) | Effect |
|---|---|---|---|
| C1 | collection / discovery (primary) | Claude Code 2.1.358 creates the transcript **after** the SessionStart / UserPromptSubmit hooks. Hook syncs and query-time (JIT) syncs only used hook `transcript_path` values that existed on disk (`discover=false`). | A running or crashed session stayed invisible until its first `Stop`. Session B's queries scanned 0 sources. |
| C2 | filtering | `is_ccmem_command` only matched commands that start with `ccmem`. Commands such as `cd … && ccmem search … \| jq`, `;` chains and `for` loops were indexed as history. | ccmem output and the "not found" chatter it produced outranked the original. |
| C3 | correlation | Only `CCMEM_SESSION_ID` was read. Claude Code exports `CLAUDE_CODE_SESSION_ID` to tool subprocesses (observed; equals the transcript stem). | The current question could not be excluded. |
| C4 | ranking | unicode61 keeps a Japanese run plus any glued ASCII as one token (`…をprice_cents_v3に変更…`). The hybrid-v1 word list therefore matched short unrelated docs. The original matched trigram + identifier, but not word. | Fusion favored the wrong docs. |
| C5 | ranking / evidence | Ranking ignored what a hit **is**: system `away_summary` recaps, answers produced after a retrieval, duplicate acknowledgments, questions and primary statements were all equal. | Recaps and retrieval-derived answers filled the default budget (the live #9). |
| C6 | normalization | Ts-less metadata header lines (`last-prompt`, `mode`, `permission-mode`, `api-request-route`) before the capture floor were classified as pre-enrollment. | False `pre_enrollment` gaps. The live 0–438 gap is exactly these headers; no conversation content. |
| C7 | diagnostics | An empty `provider.claude_path` produced `Command::new("")`, so the Claude version was never detected. | doctor said "Claude CLI not found". Hook install then left out `Interrupt`, because the version could not be verified. Same root cause as the missing Interrupt hook. |
| C8 | efficiency | `reclassify` and `rebuild` loaded all rows into memory. Coverage search re-lowercased each document up to 32× per query. | Unbounded RSS on rebuild; search CPU 2.5× higher at three-month scale (§6.3). |

Out of scope (no semantic retrieval at this stage): paraphrases whose words do not appear in the
original wording (e.g. `価格集計` when the original says `集計` and `価格` separately).

## 3. Answer: pre-enrollment gaps (bytes 0–438)

- **Intentional:** pure metadata header lines are never captured on their own.
- **New logic** in `collector::commit_batch`:
  - Before the floor, ts-less metadata lines are **undecided**.
  - The next timestamped record decides:
    - **≥ floor:** the undecided headers are captured with it.
    - **< floor:** they become a `pre_enrollment` gap.
  - A ts-less line **with text** before the floor is always a gap.
  - Undecided lines at the end of a batch are held, with the checkpoint at the first undecided
    offset. The hold is bounded at 32 records and 64 KiB; past that they are gapped.
- **Pre-enrollment content is never collected.** `pre_enrollment_summary_and_records_are_not_captured`
  asserts that pre-floor text and summaries are absent from both `events` and `raw_records.raw_bytes`.
- **Existing gaps:** the live 0–438 gaps stay open, because the fix applies only to bytes read
  from now on. Closing them would need an explicit re-read of that range. That range is metadata
  only, so leaving them open has no recall impact.

## 4. Fixes

| Area | Change |
|---|---|
| C1 discovery | `SyncOpts.scoped_discovery`. Hook and JIT syncs scan only this project's transcript dirs: the Claude-encoded root dir, nested-cwd dirs (`<encoded-root>-*`, compared after folding non-alphanumerics to `-`, at most `MAX_NESTED_DIRS`), and the dirs of known sources. Ownership resolution still decides the project, so siblings such as `project-a-old` stay excluded (default-deny). |
| C1 crash / JIT recovery | A session with no `Stop`, a partial last line (Ctrl+C) or a closed terminal is registered and read on the next query. A partial line is committed once it is complete. |
| C6 floor | Undecided / hold logic (§3). |
| C2 filtering | `shell_invokes_ccmem`: `ccmem` at a shell token boundary, followed within 5 words by a retrieval subcommand. Handles `;`, `&&`, `\|`, loops, quotes and absolute paths. Excludes `rg ccmem`, `cargo build -p ccmem`, `ls ~/Dev/ccmem-pilot` and `ccmem sync`. L2 raw records are preserved; only L1 flags change. |
| C2 rebuild | `ccmem rebuild` re-derives `tool_uses.is_ccmem` / `events.internal` in both directions and reports `internal_reclassified`. `rebuild --dry-run` reports the exact `would_reclassify_internal` (run and rolled back) and `next_index_generation`. |
| C3 correlation | Falls back to `CLAUDE_CODE_SESSION_ID` (validated; label `env_claude_code_session_id`). Excludes only the current turn, i.e. events from the latest real user prompt onward (`excluded_current_turn`). Earlier turns of the same session remain retrievable. |
| C4 ranking | The hybrid word list skips CJK terms and identifiers. Those go to the trigram, identifier and coverage lists. Coverage splits terms at script boundaries and drops hiragana. Ties break by kind priority. |
| C5 evidence (new default `hybrid-evidence-v1`) | After hybrid-v1 fusion, each candidate's score is multiplied by its evidence class (table below). Near-duplicates collapse: Jaccard ≥ 0.6 over character trigrams of the first 600 chars, in a window of `clamp(4×limit, 40, 200)`. The kept hit lists the others in `similar_event_ids`. Each hit carries `evidence`. Score method: `rrf-evidence-v1`. Deterministic; no embeddings, no model calls. |
| C7 doctor | `hooks::detect_claude` checks the provider path, then `PATH`, `~/.local/bin/claude`, `~/.claude/local/claude`, `/opt/homebrew/bin/claude` and `/usr/local/bin/claude`. `--version` has a 5 s timeout. doctor reports the version, the resolved path and `interrupt_hook_supported` (≥ 2.1.335). |
| C7 build id | `ccmem --version` and doctor `build` show the source digest, git rev, profile and executable BLAKE3. Replay manifests record `source_digest`. |
| C8 efficiency | `reclassify` and `rebuild` stream keyset batches of 500, with a single FTS `rebuild` at the end. Coverage is a Rust scalar function (`ccmem_cov`), one pass per row; a unit test proves it equals `instr(lower(text), term)`. Identifier lookups of 3+ characters are narrowed through the trigram index, then checked exactly. |

Evidence-class weights:

| Class | Weight |
|---|---|
| `user_statement` | 1.0 |
| `tool_observation` | 1.0 |
| `tool_action` | 0.85 |
| `assistant_interpretation` | 0.8 |
| `derived_memory` | 0.8 |
| other | 0.7 |
| `user_question` | 0.6 |
| `generated_summary` (system recap) | 0.55 |
| `retrieval_derived` (assistant text after a ccmem call in the same turn) | 0.4 |

User statements and verified tool observations get the same weight, so user statements are not
blindly ranked above tool evidence.

- **Unchanged:** no new background model calls, hooks, LaunchAgents, settings or migrations.
  Haiku and all model jobs stay disabled.
- **`replay` / `compare`** still default to `hybrid-v1`. Config defaults to `hybrid-evidence-v1`.

## 5. Regression tests

`cargo test --release`: 82 tests pass (41 + 14 + 6 + 7 + 5 + 9).
`cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` are clean. The release build passes.

`tests/pilot_regression.rs`:

| Test | Reproduces / asserts |
|---|---|
| `unregistered_transcript_is_recovered_by_query_time_sync` | Transcript created after the hooks, no Stop. A sibling session's JIT sync finds the decision by identifier (#1) and by short Japanese keywords. Captured exactly once; 0 gaps; an unrelated project is not registered. |
| `ccmem_compound_commands_and_current_turn_are_excluded` | Compound and loop ccmem commands and results are internal. The current turn is excluded. `rebuild --dry-run` predicts exactly what `rebuild` reclassifies and changes nothing. |
| `live_ranking_original_decision_within_default_budget` | Live #9 shape: recaps, a retrieval-derived answer, duplicate acks, a ccmem tool result, a restatement. Under default limits (≤ 5 hits, ≤ 1500 tokens): the original is in the top 2 and #1 is a `user_statement`; no ccmem tool hits; primary evidence ranks above recaps and retrieval-derived text; duplicate acks collapse. JP queries `価格カラムを変更した` / `旧カラムを集計に使わない` / `在庫管理 価格 変更` put primary evidence at rank 1–2. |
| `header_only_transcript_is_held_then_captured` | Header-only file: no false gap; headers captured once when the first record arrives. |
| `pre_enrollment_summary_and_records_are_not_captured` | Pre-floor content is absent from L1 and L2. |
| `undecided_metadata_hold_is_bounded` | 40 header lines exceed the hold bound, so they become one gap with the checkpoint at EOF. Later records are still captured. |
| `interrupted_partial_line_is_captured_once` | Ctrl+C partial line. |
| `concurrent_sessions_and_syncs_capture_exactly_once` | 3 sessions × 60 records; 4 concurrent sync/search threads; exact counts, no duplicates, no gaps; verify clean. |
| `nested_cwd_discovered_sibling_prefix_excluded` | `a/svc/api` is discovered; the sibling `project-a-old` is not. |

Unit tests:
- `source::tests::detects_ccmem_in_compound_shell_commands`
- `retrieval::tests::{japanese_sub_terms, coverage_fn_matches_sql_lower_instr}`
- `collector::pilot_tests::*`

## 6. Evaluation (synthetic, before vs after)

### 6.1 Method

- `scripts/eval/gen_corpus.py` builds a deterministic, pilot-shaped corpus (seed 7):
  - 90 days × 5 sessions/day = **450 sessions, 71,716 records, 51 MB of transcripts**.
  - Each topic contains: a decision, an acknowledgment, an optional tool observation, a system
    recap, an optional restatement with a duplicate acknowledgment, and a later retrieval session
    (question → compound `cd … && ccmem search … | jq` → JSON result echoing the decision →
    retrieval-derived answer → recap). JP dev filler fills the rest.
- Dataset: 33 cases, frozen and sealed.
  - **dev**: 20 cases, 8 topics plus 1 observation case.
  - **held_out**: 13 cases, 5 disjoint topics plus 1 observation case. Variant groups never cross
    splits. Held-out cases were not used for tuning.
- `scripts/eval/run_eval.py` runs everything in isolation: redirected `HOME`/`CCMEM_HOME`,
  minimal `PATH`, fake `launchctl`, no network, no model.
- Scenarios:
  - **old**: installed binary.
  - **new**: candidate binary.
  - **upgrade**: old store (WAL-consistent `.backup`) + candidate `rebuild`.
- Two views:
  - `replay` (k = 5, repeat 3): the frozen-snapshot IR metrics.
  - `search` with **default** limits (5 hits, 1500 tokens, JIT sync on): what an agent actually receives.
- Raw results:
  - Permanent baseline in `datasets/eval-baselines/2026-12-28/`.
    - Contents: results JSON, summary, frozen cases, and a README with binary SHAs and corpus
      parameters.
    - Home paths are redacted. Stores, transcripts and logs are excluded.
  - `full-90d.results.json` is the full-scale run. It used candidate src `1ced1642`, whose search
    and ranking code is identical to `aab5d7c1`.
  - `small-10d.results.json` used the exact final binary. It reproduces the same quality figures.

### 6.2 Retrieval quality

Replay, k = 5 (33 cases):

| Run | Hit@5 | Recall@5 | MRR@5 | Critical hit@5 (17) |
|---|---|---|---|---|
| old · hybrid-v1 | 0.606 | 0.606 | 0.362 | 0.412 |
| new · hybrid-v1 | 0.970 | 0.970 | 0.768 | 0.941 |
| **new · hybrid-evidence-v1** | **0.970** | **0.970** | **0.970** | **0.941** |
| upgrade · hybrid-evidence-v1 | 0.970 | 0.970 | 0.970 | 0.941 |

Replay by slice (old hybrid-v1 → new hybrid-evidence-v1):

| Slice | n | Hit@5 | MRR@5 |
|---|---|---|---|
| dev | 20 | 0.650 → 1.000 | 0.393 → 1.000 |
| held_out | 13 | 0.538 → 0.923 | 0.314 → 0.923 |
| code_identifier | 13 | 0.385 → 1.000 | 0.091 → 1.000 |
| japanese_short (JP NL) | 14 | 0.786 → 1.000 | 0.554 → 1.000 |
| mixed_language | 3 | 0.667 → 1.000 | 0.333 → 1.000 |
| multi_evidence | 1 | 0.000 → 0.000 | 0.000 → 0.000 |

Default `search` (what the agent sees):

| Scenario / split | Hit | MRR | Primary@1 | Noise share | Avg hits | Tokens | Critical misses |
|---|---|---|---|---|---|---|---|
| old · dev | 0.650 | 0.393 | 0.300 | 0.616 | 4.30 | 729 | price-02, queue-01, pool-01, idem-01, upload-01 |
| old · held_out | 0.538 | 0.314 | 0.154 | 0.647 | 3.92 | 670 | logs-01, tz-01, retry-01, retry-03, sku-01 |
| new · dev | 1.000 | 1.000 | 1.000 | 0.316 | 4.75 | 857 | — |
| new · held_out | 0.923 | 0.923 | 0.923 | 0.356 | 4.54 | 829 | retry-03 |

- **Noise share:** the share of hits that are recaps, ccmem commands or results,
  retrieval-derived answers or questions. With the new binary the remaining noise ranks *below*
  the primary evidence (first relevant = 1 in every dev case) and only fills spare slots.
- **False exclusion:** the relevant record was found with the decision's own session as caller
  in 5/13 cases (old) vs **13/13** (new).
- **Exactly-once capture** (full scale): raw records = events (71,716). The old binary dropped
  1,800 header lines (4 per session) as pre-enrollment.
- **Held-out miss `retry-03`** (`リトライ変更後のタイムアウト率`, label = a metrics tool result,
  `multi_evidence`): reported as is, not tuned against.

### 6.3 Resources (full scale, macOS, `/usr/bin/time -l`)

| Step | old | new |
|---|---|---|
| Initial sync (450 files) | 10.4 s, 32 MiB RSS | 10.3 s, 33 MiB |
| No-op sync | 0.11 s, 15 MiB | 0.12 s, 21 MiB |
| Rebuild | 5.9 s, **84 MiB** | 3.9 s, **24 MiB** |
| Search p50 / p95, dev (process wall) | 97 / 160 ms | 103 / 185 ms |
| Search p50 / p95, held_out | 75 / 146 ms | 88 / 112 ms |
| Search CPU p50 | 48 ms | 48 ms |
| Search peak RSS | ≤ 24 MiB | ≤ 24 MiB |
| Store size | 340 MiB | 273 MiB (cause of the difference not analyzed) |
| Model calls / network | 0 | 0 |

- **Coverage CPU:** before the `ccmem_cov` change, the candidate's search took p50 219 ms / CPU
  155 ms at this scale (old: 122 / 60 ms in the same steady-state loop). After it: p50 95 ms /
  CPU 50 ms.
- **Cost growth:** coverage remains a linear scan over `search_docs` (~30 MB of text here). At
  10× the corpus, expect roughly 10× the coverage cost (an estimate, not measured).

## 7. Remaining limitations

- **Live verification:** done on the pilot only (§9).
  - All of §8 passed, using one pilot project and synthetic decisions.
  - There has been no multi-day or multi-project operation yet.
- **Synthetic evaluation only.** The corpus is pilot-shaped but generated; real phrasing and
  noise will differ. Real-data checks are limited to the two pilot events (§8.6).
- **Paraphrases.** Queries whose words do not appear in the original are still missed. That
  needs agent-side query guidance or semantic retrieval, which is deferred by decision.
- **Held-out `retry-03`** (a metric in a tool result, asked in natural language) is missed.
- **`hybrid-v1` semantics changed** (word-list filter, coverage). Old replay baselines are not
  directly comparable, and `compare` does not flag a strategy-version mismatch.
- **Snapshots made before a rebuild become unavailable.** Replay fails closed: "event index
  changed since the snapshot; create a new snapshot" (verified on the upgrade scenario).
- **Live config strategy:**
  - It was pinned to `hybrid-v1` and was changed to `hybrid-evidence-v1` on 2026-12-28 (§9.1).
  - Older configs elsewhere may still pin `hybrid-v1`.
- **Directory-name encoding** for `_` and other non-alphanumerics was not confirmed from Claude
  Code itself. Matching is tolerant (fold to `-`), and known-source dirs act as a second path.
  If both fail, only a manual `ccmem sync --all` finds new sessions.
- **`CLAUDE_CODE_SESSION_ID`** is an observed contract in 2.1.358, not a documented one. If it
  disappears, correlation falls back to unverified and current-turn exclusion turns off.
- **`UserPromptSubmit` does not sync** (200 ms hook budget). Recovery happens at query time.
- **Coverage scan is linear** in corpus size (§6.3).
- **Existing live `pre_enrollment` gaps** (0–438) stay open (§3).

## 8. Deployment and retest procedure (approved and run on 2026-12-28; results in §9)

Run in a normal terminal (zsh or sh) with **all pilot Claude Code sessions closed**.

```sh
BK=~/ccmem-backup-20261228
S=~/.local/share/ccmem/Dev/ccmem-pilot
P=~/Dev/ccmem-pilot
NEW=~/Dev/agent-memory-app/target/release/ccmem
mkdir -m 700 -p "$BK"
```

### 8.1 Back up the installed binary

```sh
cp -p ~/.local/bin/ccmem "$BK/ccmem.2703f6cc"
shasum -a 256 "$BK/ccmem.2703f6cc"        # expect 2703f6cc86df…e82a
```

### 8.2 Back up the pilot store (WAL-consistent) and record the before state

Do this **before** installing, so the backup reflects only the old binary.

```sh
sqlite3 "$S/memory.sqlite3" ".backup '$BK/memory.sqlite3'"
sqlite3 "$BK/memory.sqlite3" "PRAGMA integrity_check"          # expect: ok
sqlite3 ~/.local/share/ccmem/registry.sqlite3 ".backup '$BK/registry.sqlite3'"
cp -p "$S/project.toml" "$S/telemetry.key" ~/.local/share/ccmem/config.toml "$BK/"
cp -p "$P/.claude/settings.local.json" "$BK/settings.local.json"
cd "$P" && ccmem --json status > "$BK/status-before.json" && ccmem --json verify > "$BK/verify-before.json"
jq '.data | {raw_records, events, search_docs, open_gaps, pre_enrollment_gaps, pending_bytes_estimate, index_generation}' "$BK/status-before.json"
```

### 8.3 Install the release build (atomic rename)

```sh
install -m 0755 "$NEW" ~/.local/bin/ccmem.new && mv -f ~/.local/bin/ccmem.new ~/.local/bin/ccmem
```

### 8.4 Verify the installed binary is the build artifact

```sh
shasum -a 256 "$NEW" ~/.local/bin/ccmem    # both 702d4a03…ee42 (or the re-recorded value)
cmp "$NEW" ~/.local/bin/ccmem && echo identical
ccmem --version                            # ccmem 0.1.0 (src aab5d7c12ccc613d, git none, release)
cd "$P" && ccmem --json doctor | jq -c '.data.checks[] | select(.check=="build" or .check=="claude_version" or .check=="hooks")'
# expect claude_version ok, version 2.1.358, interrupt_hook_supported true
```

### 8.5 Dry-run, then rebuild the pilot index only

```sh
cd "$P"
ccmem --json rebuild --project "$P" --dry-run | jq .data
#   events, current_docs, index_generation, would_reclassify_internal, next_index_generation
ccmem --json rebuild --project "$P" | jq .data
#   internal_reclassified must equal would_reclassify_internal; index_generation = next_index_generation
ccmem --json verify --project "$P" | jq '.data | {ok, problems}'
ccmem --json status --project "$P" | jq '.data | {raw_records, events, search_docs, open_gaps, pre_enrollment_gaps, pending_bytes_estimate, index_generation}'
```

- `raw_records` and `events` must equal the before values (a rebuild never touches L2).
- `search_docs` may change as ccmem commands and results become internal.

**Snapshot impact:**
- The rebuild increments `index_generation` and changes the event-index digest. Every existing
  snapshot of this project then fails replay with an integrity error; no data is lost.
- Create a new snapshot after the rebuild for any further replay:
  `ccmem snapshot create --project "$P"`.
- Old `runs/` outputs remain readable, but are not comparable with runs on the new snapshot.

### 8.6 Recheck both events and their ranking

```sh
cd "$P"
q() { qq=$1; st=$2; shift 2; ccmem --json search "$qq" --strategy "$st" --no-sync "$@" \
  | jq -r '.data.hits[] | [.rank, .event_id, .kind, (.evidence // "-"), .score.value] | @tsv'; }
q price_cents_v3 hybrid-evidence-v1 --limit 20 --max-tokens 6000   # full list: both events present
q price_cents_v3 hybrid-evidence-v1                                # default budget
q price_cents_v3 hybrid-v1                                         # comparison
q 価格カラムを変更した hybrid-evidence-v1
q '旧カラム 集計' hybrid-evidence-v1
```

Pass criteria:
- `evt-2662d941ff0feb320423` and `evt-d13c70893669318f655e` are both in the limit-20 list.
- The original is in the **default** top 5 (target: top 2).
- No ccmem `tool_use` / `tool_result` hits appear.
- Recaps (`generated_summary`) and retrieval-derived answers rank below the two events.

### 8.7 Live configuration (separate approval for each)

```sh
# (a) default strategy -> hybrid-evidence-v1 (backup already in $BK/config.toml)
/usr/bin/sed -i '' 's/^strategy = "hybrid-v1"$/strategy = "hybrid-evidence-v1"/' ~/.local/share/ccmem/config.toml
cd "$P" && ccmem --json config show | jq .data.retrieval.strategy     # "hybrid-evidence-v1"

# (b) Interrupt hook, project scope only (pilot .claude/settings.local.json; not global)
cd "$P" && ccmem hooks install --scope project --dry-run
cd "$P" && ccmem hooks install --scope project
cd "$P" && ccmem hooks status
```

### 8.8 Real-environment smoke tests (new Claude Code sessions in `$P`)

Use **new synthetic** decisions only, e.g. `notify_batch_v7` and `cache_ttl_s_v2`. After every
step, check exactly-once capture, sync state and model usage:

```sh
cd "$P"
ccmem --json status | jq '.data | {raw_records, events, open_gaps, pending_bytes_estimate, jobs_pending, model_automation_enabled}'
sqlite3 "$S/memory.sqlite3" "SELECT count(*) FROM (SELECT record_uuid FROM events WHERE record_uuid IS NOT NULL GROUP BY record_uuid HAVING count(*)>1)"   # expect 0
ccmem --json search notify_batch_v7 --no-sync | jq -r '.data.hits[] | [.rank,.event_id,.kind,.evidence] | @tsv'
```

1. **Autonomous cross-session recall.**
   - Session A: state `決定: 通知バッチは notify_batch_v7 に切り替えます。理由: notify_batch_v6 は重複送信が起きるため、v6 は今後使わないでください。`
     Then `/exit`.
   - Session B (new): ask `通知バッチはどれを使う決定でしたっけ？理由も教えて`.
   - Pass:
     - B answers v7 with the reason, finding it via ccmem itself.
     - The decision's user_prompt event exists once.
     - B's own question and answer are not in B's top hits for that turn (`excluded_current_turn ≥ 1`).
2. **Immediate recall, no Stop yet.** Start Session A and state the decision. Within seconds, and
   while A is still open, ask from Session B. Pass: B finds it; `pending_bytes_estimate` returns to 0.
3. **Ctrl+C.** In Session A, state `cache_ttl_s_v2` and press Ctrl+C during the reply. Ask from
   Session B. Pass: the decision is found once. If 8.7(b) was applied, `ccmem hooks status` lists
   `Interrupt`. Whether the hook actually fired on Ctrl+C has not been confirmed with this
   procedure; it is not needed for capture, because the next query's JIT sync recovers the line.
4. **Terminal closure.** State a decision in Session A, then close the terminal window, so no
   SessionEnd fires. Ask from a new Session B. Pass: found once via JIT sync; `verify` is ok.
5. **Concurrent sessions.** Keep two sessions open. Each states a different decision, then each
   asks for the other's. Pass: both found; no duplicates; 0 new gaps.
6. **Isolation.** From an unrelated enrolled or unenrolled directory, run
   `ccmem search notify_batch_v7`. Pass: no pilot hits (or a "project not enrolled" error); `allow_cross_project=false`.

Production readiness may be claimed only after 8.4–8.8 pass.

### 8.9 Rollback

```sh
# stop: close pilot Claude Code sessions first
install -m 0755 "$BK/ccmem.2703f6cc" ~/.local/bin/ccmem.new && mv -f ~/.local/bin/ccmem.new ~/.local/bin/ccmem
shasum -a 256 ~/.local/bin/ccmem                         # 2703f6cc…
cp -p "$S/memory.sqlite3" "$BK/memory.sqlite3.after-rebuild"   # optional evidence copy
rm -f "$S/memory.sqlite3-wal" "$S/memory.sqlite3-shm"
cp -p "$BK/memory.sqlite3" "$S/memory.sqlite3"
cp -p "$BK/config.toml" ~/.local/share/ccmem/config.toml
cp -p "$BK/settings.local.json" "$P/.claude/settings.local.json"   # only if 8.7(b) was applied
cd "$P" && ccmem --json verify | jq '.data.ok'
```

- **Data lost on rollback:** anything captured after the backup, including the smoke-test
  sessions. Their transcripts stay on disk, so a later sync re-reads them.
- **Snapshots:** made before the backup become valid again; made after it disappear.
- **Registry:** never changed by these steps; `$BK/registry.sqlite3` is a precaution only.

## 9. Live deployment results (ccmem-pilot, 2026-12-28)

Legend: **PASS** = verified in this run · **FAIL** = verified broken · **NOT RUN** = not executed.
No FAIL was observed. Backup: `BK=~/ccmem-backup-20261228` (mode 700). Rollback per §8.9 is still valid.

Deviations from §8:
- Two of the user's own Claude Code sessions in `$P` (started 16:05) stayed open and idle;
  they were not stopped. Backups used SQLite `.backup` (WAL-consistent; `integrity_check` ok).
- The smoke tests used headless `claude -p` sessions (6 model runs, `--allowedTools 'Bash(ccmem:*)'`)
  instead of interactive sessions; Ctrl+C and terminal close were approximated with SIGINT / SIGKILL.

### 9.1 Deployment steps

| # | Step | Result | Evidence |
|---|---|---|---|
| 1 | Back up binary, store, registry, config, hook settings | PASS | Binary, `memory.sqlite3` / `registry.sqlite3` (`.backup`, integrity ok), project.toml, telemetry.key, config.toml, install-state.json, pilot `settings.local.json`, before status/verify. Before: raw 198 / events 198 / docs 29 / gaps 2 (pre_enrollment) / idx-1 |
| 2 | Install `aab5d7c1` binary | PASS | Full SHA-256 `702d4a03…ee42` on both files; `cmp` identical; doctor: build ok, Claude 2.1.358 found, `interrupt_hook_supported` true, scheduler not installed, automation off |
| 3 | Rebuild dry-run → rebuild (pilot only) | PASS | Dry-run: events 198, docs 29, idx-1, `would_reclassify_internal` 6 (3 compound ccmem `tool_use` + their 3 `tool_result`), next idx-2. Rebuild: `internal_reclassified` 6, idx-2, 4 ms; raw/events unchanged; verify ok |
| 4 | Default strategy → `hybrid-evidence-v1` | PASS | config diff is the single `strategy` line; `config show` and search report `hybrid-evidence-v1`; `project_settings` empty; the pilot is the only enrolled project, so no other project is affected |
| 5 | Interrupt hook, project scope only | PASS | Diff of pilot `.claude/settings.local.json` is the Interrupt entry only; `hooks status` lists it; `~/.claude/settings.json` SHA-256 unchanged |
| 6 | Existing 2 user events with default search | PASS | See table below; no ccmem tool hits in the top 5 |

Step 6, default search (5 hits, ≤ 1500 tokens):

| Query | `evt-2662d941…` (original) | `evt-d13c7089…` (restatement) |
|---|---|---|
| `price_cents_v3` | #1 | #2 |
| `価格カラムを変更した` | #1 | #2 |
| `旧カラム 集計` | #2 | #1 |
| `在庫管理 価格 変更` | #1 | #2 |
| `在庫管理` | #1 | #2 |

Before the fix, the original ranked #9 with `--limit 20`. With `--limit 20 --max-tokens 6000`,
7 hits are returned and the retrieval-derived answers rank #6–7.

### 9.2 Smoke tests (new synthetic decisions only)

| # | Test | Result | Evidence |
|---|---|---|---|
| 7.1 | Autonomous cross-session recall | PASS | Session B called `ccmem search` by itself (2 queries) and answered `notify_batch_v7` with the reason, citing `evt-5f7e282f…`. retrieval_ops: correlation `env_claude_code_session_id`, strategy `hybrid-evidence-v1`, 5 hits / 1500 tokens. B's compound tool events are internal. The user_prompt is stored once. Later searches rank A's statement #1 and B's answer (retrieval_derived) #3. `excluded_current_turn` was not checked. |
| 7.2 | Immediate recall, before Stop | PASS | A search from an outside shell found the decision about 6 s after A started, before A's Stop (about 8 s). |
| 7.3 | Ctrl+C, capture (SIGINT approximation) | PASS | `cache_ttl_s_v2`: the transcript has `interruptedByCancel:true`; found at #1, exactly once. |
| 7.3 | Ctrl+C, Interrupt hook fires (interactive) | PASS | Session `e8471b83`, `audit_storage_v6` (§9.3). Headless SIGINT does not fire it: only SessionStart, UserPromptSubmit and SessionEnd ran there. |
| 7.4 | Terminal close, capture (SIGKILL approximation) | PASS | `export_chunk_kb_v4`: no Stop or SessionEnd fired, and the source was not registered. JIT `scoped_discovery` found it at #1, once; verify ok. |
| 7.4 | Real terminal-window close | PASS | Session `1e1c1537`, `search_cap_v2` (§9.3). |
| 7.5 | Concurrent sessions | PASS | E1 (`image_resize_mode_v3`) and E2 ran in parallel. E2 recalled `export_chunk_kb_v4` with the reason. All 4 synthetic decisions are stored once; duplicate `record_uuid` 0; verify ok. Caveat: the background shell-search loop ran only one iteration (script bug), so high-frequency concurrent polling is covered only by the synthetic regression test. |
| 7.6 | Project isolation | PASS | From `~/Dev/agent-memory-app` and `/tmp`, searches return `not_enrolled` with 0 hits. All 8 sources are under the pilot transcript directory; `allow_cross_project=false`. |
| 8a | Dashboard in a real browser | PASS | Loopback one-time login. The Overview and Retrieval tabs render pilot data: 8 sessions, 461 events, gaps 2. Queries appear only as hashes (`query_text` unknown). The process was stopped afterwards. |
| 8b | Improvement bundle | PASS | 19 files, 54 trace rows. Privacy flags: `raw_content_included` / `query_text_included` / `paths_included` all false. A scan for the synthetic decision strings, home paths and key patterns found 0 matches. All 54 `query_text` values are null. |
| 9 | Synthetic eval persisted | PASS | `datasets/eval-baselines/2026-12-28/` |

The bundle reports a zero-result rate of 0.33 (16 of 49 searches):
- 7 were before the fix (`hybrid-v1`, idx-1).
- 9 were after the fix. Their timestamps fall before the target session wrote its decision:
  - 8 were 7.2 polls before A's decision (14:25:39–44 Z);
  - 1 was a query before E1 started (14:28:02 Z).

These zero results are expected misses and do not count as retrieval failures.

Final state:
- raw 461 = events 461 / docs 50 / open gaps 2 (the original pre_enrollment gaps; no new gaps).
- pending 0 / sessions 8 / sources 8 / jobs pending 0 / model automation false / verify ok.
- No ccmem launchd entries. Global hooks are unchanged. Haiku and model jobs are off.

### 9.3 Manual interactive checks

Both checks used interactive sessions in `~/Dev/ccmem-pilot`.

Evidence sources:
- The transcript, read with `jq` / `rg`.
- Store tables, read with SELECT only.
- Search and verify, run on a WAL-consistent `/tmp` copy of the store so that no
  `retrieval_ops` row was written. The live count stayed at 60.

| # | Check | Result | Evidence |
|---|---|---|---|
| 1 | Interactive Ctrl+C / Interrupt hook (`audit_storage_v6`, session `e8471b83`) | PASS | See below |
| 2 | Real terminal-window close (`search_cap_v2`, session `1e1c1537`) | PASS | See below |
| 3 | Interactive cross-session recall (optional) | NOT RUN | Covered by headless 7.1 only |

**Check 1: interactive Ctrl+C**
- Hooks:
  - UserPromptSubmit at 14:44:14.468Z.
  - The API request followed at 14:44:14.496Z.
  - `Interrupt` fired at 14:44:18.717Z (source `user`, reason `stop`, same `prompt_id`).
- Transcript:
  - There is no assistant record and no cancel marker.
  - So the interruption is evidenced by the hook, not by the transcript.
  - Possible cause (inferred): it stopped before the first assistant block was written.
- Capture:
  - The user prompt is stored once (`evt-ef1f975d081c2bd0ac18`); duplicate `record_uuid` count is 0.
  - It was captured by the hook-triggered sync at the Interrupt (`trigger=hook`, 36 records,
    387,743 bytes = the full file).
  - The source was registered with `discovered_via=hook`.
  - The earlier UserPromptSubmit did not capture it, because that hook skips discovery by design.
- Search: the prompt ranks #1 for `audit_storage_v6`, `監査ログ 保存方式`, `日付単位 分割` and `監査ログ`.
- Integrity:
  - verify ok; raw = events.
  - No new gaps.
  - `committed_offset` = file size.

**Check 2: real terminal-window close**
- Hook: `SessionEnd` fired at 14:38:16.017Z.
- Capture:
  - The hook sync at 14:38:16.018Z captured 38 records.
  - The source was registered with `discovered_via=hook`, and `committed_offset` = file size (388,724).
  - The user prompt is stored once (`evt-b5ad5f46ea6b1ad34aff`).
  - The path was the SessionEnd hook, not the query-time sync.
- Search: the prompt ranks #1.
- Integrity: verify ok; no new gaps.

## 10. Final summary (2026-12-28)

### 10.1 Results

| Area | Result | Detail |
|---|---|---|
| Automated tests | PASS | `cargo test --release`: 41 + 14 + 6 + 7 + 5 + 9 = **82 passed**; clippy `-D warnings` and fmt clean. Re-run on the committed tree (src `b4f0f9e2`). |
| Synthetic eval: replay, k = 5, 33 cases | PASS | Old → new (`hybrid-evidence-v1`): Hit@5 0.606 → **0.970**, MRR@5 0.362 → **0.970**, critical hit 0.412 → **0.941**. The baseline is in `datasets/eval-baselines/2026-12-28/`. |
| Synthetic eval: default search | PASS | dev hit/MRR 0.650/0.393 → **1.000/1.000**. held_out 0.538/0.314 → **0.923/0.923**. False exclusion 5/13 → **13/13**. |
| Synthetic eval: resources | PASS | Steady search p50 about 95 ms / CPU about 50 ms, close to the old binary. Rebuild 5.9 s → 3.9 s; peak RSS 84 → 24 MiB. |
| Live deployment, steps 1–6 | PASS | §9.1 |
| Live smoke tests 7.1–7.6, 8a, 8b, 9 | PASS | §9.2 |
| Manual Ctrl+C and terminal close | PASS | §9.3 |
| Optional interactive cross-session recall | NOT RUN | The headless equivalent (7.1) passed. |

No FAIL was observed.

### 10.2 Known limitations

- **Synthetic evaluation:** templates generate the vocabulary and the noise. Real-data checks
  cover the pilot's own synthetic decisions only.
- **Paraphrases:** if a query shares no words with the original, it is missed. Semantic retrieval
  is deferred by decision: no embeddings and no extra LLM calls.
- **`retry-03`** (multi_evidence) is still missed.
- **Interrupt path:** the headless SIGINT path does not fire the Interrupt hook. Capture there
  relies on SessionEnd or on query-time sync.
- **Interrupted turns:** the transcript may have no assistant record or cancel marker.
- **UserPromptSubmit does not discover new sources** (200 ms budget). A brand-new session becomes
  searchable at its next hook with discovery or at query-time sync. Measured gaps: about 4 s
  (Ctrl+C test) and about 5 s (terminal-close test).
- **Undocumented contract:** `CLAUDE_CODE_SESSION_ID` is observed in Claude Code 2.1.358 but not
  documented. If it changes, current-turn exclusion turns off and correlation becomes unverified.
- **Old snapshots after a rebuild** become unavailable and fail closed. `compare` does not flag
  a strategy-version mismatch.
- **Coverage scan cost** grows linearly with corpus size (§6.3).
- **The two `pre_enrollment` gaps** (0–438) in the pilot stay open, by design (§3).

### 10.3 Unverified items

Each item names where it would be checked.

- **Multi-day operation:**
  - retention, housekeeping and store growth over days to weeks;
  - check in trial operation via `ccmem status` and the dashboard.
- **More than one enrolled project at once:** check when the second trial project is enrolled.
- **LaunchAgent (§10.6):**
  - Only dry-run so far; the scheduled run is not installed or run.
  - Confirm `launchctl print`, the logs and an idle sync after enabling.
- **Claude Code upgrades beyond 2.1.358:**
  - hook names, the transcript format and the session-id env var;
  - re-run `ccmem doctor` and §9.2 7.1–7.2 after each upgrade.
- **Interactive `/recall` skill:** the frontmatter format is still unverified.
- **Model jobs:** Haiku, encode and consolidate stay disabled and untested in live use.
- **Long transcripts and very large sessions in live use:** synthetic only so far.

### 10.4 Trial operation vs customer production

| | Trial operation (approved state) | Customer production (not approved) |
|---|---|---|
| Scope | Developer-owned projects with no customer data | Projects that contain customer transcripts |
| Hooks | Project scope only (`.claude/settings.local.json`) | Needs a separate review |
| Model jobs and Haiku | Off | Needs a separate approval and budget |
| Global hooks and LaunchAgent | Off; LaunchAgent only after explicit approval (§10.6) | Needs a separate review |
| Exit criteria | The §10.3 items checked over a few weeks; no FAIL in §9.2-style rechecks | Data-handling policy, retention and threat-model review (`docs/THREAT_MODEL.md`) |

### 10.5 Baseline commit

- The local commit "v0.1.1 equivalent baseline" contains source, docs, schemas, migrations,
  synthetic datasets and the eval baseline.
- Excluded by `.gitignore` or by content:
  - `target/`;
  - `*.sqlite3*`;
  - stores, backups, transcripts and raw logs.
- A path and secret scan was run before committing.
- `Cargo.toml` still says `0.1.0`. Bumping it would change the src digest and require a
  redeploy, so the version is recorded in the commit message only.

### 10.6 LaunchAgent (periodic sync): dry-run only, not enabled

`ccmem scheduler install --dry-run`:
- writes nothing and does not call `launchctl`;
- is currently `installed: false`.

The plan:

| Key | Value |
|---|---|
| Label | `dev.ccmem.maintenance` |
| Plist | `~/Library/LaunchAgents/dev.ccmem.maintenance.plist` (mode 0600, owned by ccmem) |
| Program | `~/.local/bin/ccmem --quiet maintenance` |
| Schedule | `StartCalendarInterval` at 00, 03, 06, 09, 12, 15, 18 and 21:00; `RunAtLoad` true; no KeepAlive |
| Priority | `ProcessType` Background, `LowPriorityIO`, `Nice` 10 |
| Environment | `PATH=/usr/bin:/bin:/usr/sbin:/sbin` |
| Logs | `~/.local/share/ccmem/logs/maintenance.{out,err}.log` |
| Work per run | For each enabled project: sync with discovery (time-budgeted), then housekeeping. Housekeeping prunes old telemetry, runs a WAL checkpoint and only reports expired raw data, never deleting it. Model jobs run only if `encoding.enabled` **and** `budget.automation_enabled` are true; both are `false` now. |

To enable (requires approval):

```sh
ccmem scheduler install --dry-run                 # review the plist again
ccmem scheduler install                           # write the plist and bootstrap gui/$UID
ccmem scheduler status                            # installed true, loaded true
launchctl print gui/$(id -u)/dev.ccmem.maintenance | head -20
tail -n 20 ~/.local/share/ccmem/logs/maintenance.err.log
```

To disable: `ccmem scheduler uninstall --dry-run`, then `ccmem scheduler uninstall`.

Note: `RunAtLoad` runs one sync immediately at bootstrap. Hooks and query-time sync already
cover capture, so the LaunchAgent is a safety net, not a requirement.
