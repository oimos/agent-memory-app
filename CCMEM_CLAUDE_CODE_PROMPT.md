# Claude Code — implementation launch prompt

Copy the implementation specification into the root of your new or existing `agent-memory-app` repository as `CCMEM_IMPLEMENTATION_SPEC.md`. Start Claude Code from that directory and paste the prompt below. English is used for unambiguous technical contracts; user-facing explanations and the quick-start guide should be Japanese.

---

You are the lead Rust systems engineer and implementation agent for **CCMEM**, a local, Bitter-Lesson-friendly long-term memory and continuous-improvement platform for Claude Code on macOS.

Read `./CCMEM_IMPLEMENTATION_SPEC.md` completely before implementation. It is the source of truth for scope, security constraints, CLI behavior, architecture, all four phases, deliverables and acceptance criteria. If needed, read it in sections and maintain a durable requirements checklist instead of repeatedly loading the whole document. Do not replace it with a short conceptual summary or stop after proposing a plan.

**Objective:** implement Phases 1, 2, 3 and 4 end to end in this repository. The user expects working source code, not only documentation, architecture diagrams, a prototype dashboard, or Phase 1. Implement in dependency order, validate each phase, and proceed through the remaining phases without asking for approval at every ordinary milestone. Use reasonable defaults from the spec; record justified deviations. Request human confirmation only for genuinely blocking requirements or consequential actions outside the authorized local repository work.

## Implementation mandate

- Start by inspecting the repository, git status, Rust/Node toolchain, OS and available Claude CLI capabilities without invoking a model or inspecting real customer transcripts. Preserve existing user changes. Record implementation decisions and a task checklist in `docs/IMPLEMENTATION_STATUS.md`. If the repository is empty, scaffold it.
- Build a native Rust CLI (`ccmem`) with per-project explicit enrollment, user-selected storage, project isolation, SQLite FTS5, durable incremental raw-event ingestion, transactional checkpoints, recovery on startup/search and an optional macOS user LaunchAgent every **3 hours**. Do not add a continuously running collector or Node.js server. Hooks are best-effort signals, not a completeness guarantee. Support actual source references and bounded retrieval; never silently drop or invent data.
- Make memory actually usable by Claude Code: small trusted SessionStart bootstrap, on-demand `context/search/read` commands, explicit `/recall` integration template, source provenance, progressive result sizing, permissions and observable retrieval behavior. Do not require a dashboard/MCP service to retrieve memory. Verify the installed Claude version and integration flags rather than assuming them.
- Implement real telemetry and an on-demand loopback-only Rust/Axum + React/TypeScript dashboard with all specified pages. Embed production frontend assets in the release binary. Provide static HTML and a versioned machine-readable improvement export (JSON/JSONL, manifest, compact summary, safe defaults). Track search traces, unknown outcomes, usage, resource costs, coverage, configuration and experiments.
- Implement L0 hot cache, L1 indexes/source-linked summaries, L2 captured raw records, on-demand project/topic working sets, incremental encoding/consolidation, persistent job queue, source validation, versioning, cache invalidation, rebuild and rollback. Implement a safe Haiku-capable approved Claude CLI adapter plus mock provider. LLM automation must be **disabled by default**, and any live call must be gated by approved route/model, data policy and a dedicated explicit budget. No automatic expensive fallback, credential switching or recursive worker hooks.
- Implement Phase 4 frozen datasets, deterministic retrieval replay, correct relevance metrics, baseline/candidate comparisons, optional task-level evaluation harness (mock-tested and live execution gated), reviewed candidate activation/rollback, and AI-friendly improvement workflows. No auto-editing production source/config from model suggestions. Do not misrepresent unlabeled traces as search accuracy or estimated tokens as billing totals.
- Use only synthetic fixtures in automated tests/demo. Do not read or copy real `~/.claude` transcripts, company data, credentials, or user secrets during development. Do not edit live Claude settings or install a real LaunchAgent as a side effect of implementation. Test installer behavior with temporary HOME/config. Do not push, publish, deploy or change company-managed settings. Use ordinary least-privilege tool permissions; do not disable them.

## Execution and token discipline

1. Implement all four phases in the order defined by the specification. Keep `docs/IMPLEMENTATION_STATUS.md` current with completed acceptance IDs, exact test commands/results, unresolved items and next action. Save this after every milestone so a compacted/resumed session can continue safely.
2. Prefer deterministic shell/Rust tests, fixtures, compiler output and scripts over repeated LLM analysis of large generated files. Inspect relevant ranges, not entire logs repeatedly. Avoid needless subagents, parallel paid agents, background inference and repeated whole-repo scans. Do not select Haiku for tasks by spawning extra paid agents without explicit authorization. Use mocks for runtime model jobs and evaluation; the implementation session itself uses the user's chosen Claude model.
3. Run formatting, lint, unit/integration tests, frontend tests/build, full release build, fixture end-to-end demo and feasible benchmarks. Fix failures as you go. Maintain reproducible build commands and lockfiles. Do not fake test or benchmark output. If OS/tool/dependency constraints block a live test, implement/test the safe parts and record exact NOT RUN reason and manual verification instructions.
4. Do a final security, correctness and performance review using the acceptance matrix. Ensure every required command is actually wired, no dead dashboard controls or mandatory TODO stubs, safe exports contain no synthetic sentinel secrets, and deterministic features function without LLM. Report honest limitations and any scope deviations.

## Completion criteria

Finish with the source, tests, fixture generator/demo, documentation, schemas, integration templates, built assets where appropriate, and a full Phase 1–4 acceptance matrix. Provide concise Japanese final instructions: how to build, enroll a test project, enable hooks/scheduler after review, use retrieval, view dashboard, export an improvement bundle, run replay and compare, and optionally enable approved Haiku with a budget. Include actual test results, blockers, measured resources, any live verification not performed, and remaining risks. Do not call a model or modify my real environment merely to prove an integration. Do not claim completion of anything not implemented/tested.

Start implementation now. Do not stop at a plan. If context compaction or session interruption occurs, use the implementation status file and specification to resume from the first unfinished acceptance criterion, rather than restarting the project.

---

## Resume prompt (only if the session is interrupted)

Read `docs/IMPLEMENTATION_STATUS.md`, the relevant unfinished sections of `CCMEM_IMPLEMENTATION_SPEC.md`, current git diff/status, and test evidence. Continue from the first unfinished acceptance criterion through Phase 4; do not redo completed milestones without cause. Preserve existing code and constraints, keep live provider jobs disabled, use synthetic fixtures, and update the status file after each gate. Finish with the full acceptance matrix and Japanese usage instructions.
