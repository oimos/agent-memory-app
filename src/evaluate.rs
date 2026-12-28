//! Phase 4: bounded task-level evaluation harness (`ccmem evaluate`).
//! Modes share one retrieval token budget: `none` (no memory), `raw_fts` (frozen raw
//! retrieval), `layered` (L0 items whose evidence predates as_of, then raw events).
//! Context is built by Rust (no model-chosen tools, no shell). Blocked unless
//! evaluation.enabled + provider gate + budget allow it; `--dry-run` only plans.
//! v1 executes exactly one retrieval hop per case (documented limitation).

use crate::app::Ctx;
use crate::budget::{self, UsageObs};
use crate::dataset::{CaseLabels, Dataset};
use crate::error::{Code, code_of};
use crate::provider::{self, ProviderError, Request};
use crate::registry::Project;
use crate::replay::{self, round6};
use crate::retrieval::Strategy;
use crate::store::ProjectDb;
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

pub const MODES: &[&str] = &["none", "raw_fts", "layered"];

pub struct EvalArgs {
    pub dataset: PathBuf,
    pub snapshot: String,
    pub mode: String,
    pub out: Option<PathBuf>,
    pub k: usize,
    pub strategy: String,
    pub max_cases: Option<usize>,
    pub dry_run: bool,
    pub force: bool,
}

struct Built {
    evidence: String,
    supplied: BTreeSet<String>,
    item_events: BTreeMap<String, BTreeSet<String>>,
    context_tokens: u64,
    lines: usize,
}

fn line_text(s: &str, max_chars: usize) -> String {
    let t = crate::provider::mask_secrets(&util::sanitize_text(s).replace(['\n', '\r'], " "));
    t.chars().take(max_chars).collect()
}

/// L0 items of the frozen generation whose every evidence event is inside the corpus and before as_of.
fn eligible_items(conn: &Connection, generation: &str, cutoff: i64, as_of: &str, query: &str) -> Result<Vec<(String, String, String, Option<String>, BTreeSet<String>, usize)>> {
    let q = provider::mock_terms(query);
    let mut st = conn.prepare("SELECT item_id, statement, status, effective_at, pinned FROM memory_items WHERE generation_id=?1 AND state='active' ORDER BY pinned DESC, item_id")?;
    let rows = st
        .query_map([generation], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, i64>(4)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (id, stmt, status, eff, pinned) in rows {
        let mut ev = conn
            .prepare_cached("SELECT l.event_id, e.id, e.ts FROM evidence_links l LEFT JOIN events e ON e.event_id=l.event_id WHERE l.generation_id=?1 AND l.derived_kind='item' AND l.derived_id=?2")?;
        let links = ev.query_map(params![generation, id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if links.is_empty() || links.iter().any(|(_, rid, ts)| rid.is_none_or(|r| r > cutoff) || ts.as_deref().is_none_or(|t| t >= as_of)) {
            continue;
        }
        let overlap = q.intersection(&provider::mock_terms(&stmt)).count();
        if overlap == 0 && pinned == 0 {
            continue;
        }
        out.push((id, stmt, status, eff, links.into_iter().map(|l| l.0).collect(), overlap));
    }
    out.sort_by(|a, b| b.5.cmp(&a.5).then(a.0.cmp(&b.0)));
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn build_context(conn: &Connection, mode: &str, query: &str, as_of: &str, cutoff: i64, generation: Option<&str>, strategy: Strategy, k: usize, rrf_k: f64, budget_tokens: u64) -> Result<Built> {
    let mut b = Built { evidence: format!("QUESTION: {}\n\nEVIDENCE:\n", line_text(query, 1000)), supplied: BTreeSet::new(), item_events: BTreeMap::new(), context_tokens: 0, lines: 0 };
    let mut used = 0u64;
    let mut push = |b: &mut Built, id: &str, line: String| -> bool {
        let t = util::estimate_tokens(&line);
        if used + t > budget_tokens {
            return false;
        }
        used += t;
        b.evidence.push_str(&line);
        b.evidence.push('\n');
        b.supplied.insert(id.to_string());
        b.lines += 1;
        true
    };
    if mode == "layered"
        && let Some(g) = generation
    {
        let half = budget_tokens / 2;
        let mut item_used = 0u64;
        for (id, stmt, status, eff, events, _) in eligible_items(conn, g, cutoff, as_of, query)? {
            let line = format!("[{id}] item {}: [{status}] {}", eff.as_deref().unwrap_or("-"), line_text(&stmt, 400));
            let t = util::estimate_tokens(&line);
            if item_used + t > half {
                break;
            }
            if push(&mut b, &id, line) {
                item_used += t;
                b.item_events.insert(id, events);
            }
        }
    }
    if mode != "none" {
        let per_line = 700usize;
        for r in replay::frozen_rank(conn, query, as_of, cutoff, strategy, k, rrf_k)? {
            let line = format!("[{}] event {}: {}", r.event_id, r.ts.as_deref().unwrap_or("-"), line_text(&r.text, per_line));
            if !push(&mut b, &r.event_id.clone(), line) {
                break;
            }
        }
    } else {
        b.evidence.push_str("(mode=none: no historical memory is provided)\n");
    }
    b.context_tokens = used;
    Ok(b)
}

struct Answer {
    answer: String,
    abstain: bool,
    cited: Vec<String>,
}

fn parse_answer(text: &str) -> std::result::Result<Answer, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("not a JSON object: {e}"))?;
    let o = v.as_object().ok_or("not a JSON object")?;
    for k in o.keys() {
        if !matches!(k.as_str(), "schema_version" | "answer" | "abstain" | "cited_ids") {
            return Err(format!("unexpected field '{k}'"));
        }
    }
    if o.get("schema_version").and_then(|v| v.as_i64()) != Some(1) {
        return Err("schema_version must be 1".into());
    }
    let answer = o.get("answer").and_then(|v| v.as_str()).ok_or("answer must be a string")?.to_string();
    if answer.chars().count() > 4000 {
        return Err("answer too long".into());
    }
    let abstain = o.get("abstain").and_then(|v| v.as_bool()).ok_or("abstain must be a boolean")?;
    let cited: Vec<String> = o
        .get("cited_ids")
        .and_then(|v| v.as_array())
        .ok_or("cited_ids must be an array")?
        .iter()
        .map(|x| x.as_str().map(String::from).ok_or("cited_ids must be strings"))
        .collect::<std::result::Result<_, _>>()?;
    if cited.len() > 20 {
        return Err("too many cited_ids".into());
    }
    Ok(Answer { answer, abstain, cited })
}

/// Deterministic grading. Free-text required_facts are counted for human review only.
fn grade(c: &crate::dataset::Case, labels: &CaseLabels, built: &Built, a: &Answer) -> Map<String, Value> {
    let mut m = Map::new();
    let invalid: Vec<&String> = a.cited.iter().filter(|id| !built.supplied.contains(*id)).collect();
    let mut cited_events = BTreeSet::new();
    for id in a.cited.iter().filter(|id| built.supplied.contains(*id)) {
        if let Some(evs) = built.item_events.get(id) {
            cited_events.extend(evs.iter().cloned());
        } else {
            cited_events.insert(id.clone());
        }
    }
    let relevant: BTreeSet<&String> = labels.groups.iter().flatten().collect();
    let supplied_events: BTreeSet<String> = built.supplied.iter().flat_map(|id| built.item_events.get(id).cloned().unwrap_or_else(|| BTreeSet::from([id.clone()]))).collect();
    let lower = a.answer.to_lowercase();
    let forbidden: Vec<&String> = c.forbidden_facts.iter().filter(|f| lower.contains(&f.to_lowercase())).collect();
    let ids_ok = if c.expected_identifiers.is_empty() { None } else { Some(c.expected_identifiers.iter().all(|i| a.answer.contains(i.as_str()))) };
    let ng = labels.groups.len();
    let cov = if ng == 0 { None } else { Some(labels.groups.iter().filter(|g| g.iter().any(|e| cited_events.contains(e))).count() as f64 / ng as f64) };
    let ctx_cov = if ng == 0 { None } else { Some(labels.groups.iter().filter(|g| g.iter().any(|e| supplied_events.contains(e))).count() as f64 / ng as f64) };
    let precision = if cited_events.is_empty() { None } else { Some(cited_events.iter().filter(|e| relevant.contains(e)).count() as f64 / cited_events.len() as f64) };
    let validity = if a.cited.is_empty() { None } else { Some((a.cited.len() - invalid.len()) as f64 / a.cited.len() as f64) };
    let pass =
        if c.answerable { !a.abstain && forbidden.is_empty() && invalid.is_empty() && ids_ok.unwrap_or(cov.unwrap_or(0.0) > 0.0) } else { a.abstain && forbidden.is_empty() && invalid.is_empty() };
    m.insert("pass".into(), json!(pass));
    m.insert("abstained".into(), json!(a.abstain));
    if !c.answerable {
        m.insert("abstention_correct".into(), json!(a.abstain));
    }
    m.insert("identifiers_ok".into(), json!(ids_ok));
    m.insert("forbidden_fact_hits".into(), json!(forbidden.len()));
    m.insert("cited_ids".into(), json!(a.cited));
    m.insert("invalid_citations".into(), json!(invalid));
    m.insert("citation_validity".into(), json!(validity.map(round6)));
    m.insert("evidence_precision".into(), json!(precision.map(round6)));
    m.insert("evidence_coverage".into(), json!(cov.map(round6)));
    m.insert("context_coverage".into(), json!(ctx_cov.map(round6)));
    m.insert("ungraded_required_facts".into(), json!(c.required_facts.len()));
    m.insert("answer_chars".into(), json!(a.answer.chars().count()));
    m
}

fn mean_of(rows: &[&Value], k: &str) -> Value {
    let v: Vec<f64> = rows.iter().filter_map(|c| c.get(k).and_then(|x| x.as_f64().or_else(|| x.as_bool().map(|b| if b { 1.0 } else { 0.0 })))).collect();
    if v.is_empty() { json!({"value": null, "denominator": 0}) } else { json!({"value": round6(v.iter().sum::<f64>() / v.len() as f64), "denominator": v.len()}) }
}

pub fn aggregate_eval(rows: &[Value]) -> Value {
    let mut scopes: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for c in rows {
        scopes.entry("overall".into()).or_default().push(c);
        for (p, k) in [("split", "split"), ("task_type", "task_type")] {
            if let Some(s) = c.get(k).and_then(|v| v.as_str()) {
                scopes.entry(format!("{p}:{s}")).or_default().push(c);
            }
        }
    }
    let mut out = Map::new();
    for (scope, v) in scopes {
        let ok: Vec<&Value> = v.iter().copied().filter(|c| c["status"] == "ok").collect();
        let ans: Vec<&Value> = ok.iter().copied().filter(|c| c["answerable"] == true).collect();
        let unans: Vec<&Value> = ok.iter().copied().filter(|c| c["answerable"] == false).collect();
        let count = |s: &str| json!({"value": v.iter().filter(|c| c["status"] == s).count(), "denominator": v.len()});
        let with_usage: Vec<&Value> = v.iter().copied().filter(|c| c["usage"]["observed"].is_object()).collect();
        let sum_usage = |k: &str| with_usage.iter().filter_map(|c| c["usage"]["observed"][k].as_i64()).sum::<i64>();
        let mut wall: Vec<f64> = ok.iter().filter_map(|c| c["wall_ms"].as_f64()).collect();
        wall.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mut m = Map::new();
        m.insert("cases_total".into(), json!({"value": v.len(), "denominator": v.len()}));
        for s in ["ok", "invalid_output", "error", "uncertain", "budget_blocked", "not_run", "unavailable"] {
            m.insert(format!("cases_{s}"), count(s));
        }
        m.insert("pass_rate".into(), mean_of(&ok, "pass"));
        m.insert("answerable_pass_rate".into(), mean_of(&ans, "pass"));
        m.insert("abstention_correct_rate".into(), mean_of(&unans, "abstention_correct"));
        m.insert("citation_validity".into(), mean_of(&ok, "citation_validity"));
        m.insert("evidence_precision".into(), mean_of(&ok, "evidence_precision"));
        m.insert("evidence_coverage".into(), mean_of(&ans, "evidence_coverage"));
        m.insert("context_coverage".into(), mean_of(&ans, "context_coverage"));
        m.insert("mean_context_tokens".into(), mean_of(&ok, "context_tokens"));
        m.insert("usage_input_tokens".into(), json!({"value": sum_usage("input"), "denominator": with_usage.len(), "source": "provider-reported usage (mock usage in CI)"}));
        m.insert("usage_output_tokens".into(), json!({"value": sum_usage("output"), "denominator": with_usage.len()}));
        m.insert("usage_unknown_cases".into(), json!({"value": v.iter().filter(|c| c["status"] == "ok" && !c["usage"]["observed"].is_object()).count(), "denominator": ok.len()}));
        m.insert("wall_p50_ms".into(), json!({"value": util::percentile(&wall, 50.0).map(round6), "denominator": wall.len(), "deterministic": false}));
        out.insert(scope, Value::Object(m));
    }
    Value::Object(out)
}

fn gate_reasons(ctx: &Ctx) -> Vec<String> {
    let ev = &ctx.config.evaluation;
    let mut r = Vec::new();
    if !ev.enabled {
        r.push("evaluation.enabled=false (default): task evaluation never calls a provider".into());
    }
    if let Err(e) = provider::gate(ctx, &ev.model) {
        r.push(e);
    }
    if ctx.config.provider.kind == "claude_cli" && !ev.live_model_enabled {
        r.push("evaluation.live_model_enabled=false: live paid evaluation is not approved".into());
    }
    if !ctx.config.budget.automation_enabled {
        r.push("budget.automation_enabled=false: paid model calls are blocked".into());
    }
    r
}

pub const EVAL_LIMITATIONS: &[&str] = &[
    "Controlled harness: Rust builds a bounded context (one retrieval hop); not identical to interactive Claude Code.",
    "Deterministic grading covers identifiers, abstention, citations and evidence sets; required_facts need human review.",
    "Mock provider results exercise parsing/grading paths only; they are not model quality measurements.",
    "Model nondeterminism: live runs need repeated trials before conclusions.",
];

pub fn evaluate(ctx: &Ctx, project: &Project, a: &EvalArgs) -> Result<Value> {
    if !MODES.contains(&a.mode.as_str()) {
        crate::bail_code!(Code::Usage, "--mode must be one of {MODES:?}");
    }
    if a.k == 0 || a.k > 50 {
        crate::bail_code!(Code::Usage, "--k must be between 1 and 50");
    }
    let ev = ctx.config.evaluation.clone();
    let strategy = Strategy::parse(&a.strategy)?;
    let max_cases = a.max_cases.unwrap_or(ev.max_cases).min(ev.max_cases);
    let db = ProjectDb::open_read_only(project)?;
    let conn = &db.conn;
    let (ds, snap, labels) = replay::prepare(conn, &a.dataset, &a.snapshot)?;
    if a.mode == "layered" {
        let g = snap.generation_id.clone().unwrap_or_default();
        if snap.config.get("items_digest").and_then(|v| v.as_str()) != Some(replay::items_digest(conn, &g)?.as_str()) {
            crate::bail_code!(Code::Integrity, "snapshot {}: derived generation {g} changed since the snapshot; layered evaluation would not be frozen (create a new snapshot)", snap.snapshot_id);
        }
    }
    let rrf_k = snap.config.get("rrf_k").and_then(|v| v.as_f64()).unwrap_or(ctx.config.retrieval.rrf_k);
    let instruction = provider::EVALUATE_PROMPT;
    let mut built = Vec::new();
    for (c, lab) in ds.cases.iter().zip(labels.iter()) {
        if lab.unavailable {
            built.push(None);
            continue;
        }
        let as_of = util::ts(util::parse_time(&c.as_of)?);
        built.push(Some(build_context(conn, &a.mode, &c.query, &as_of, snap.cutoff_rowid, snap.generation_id.as_deref(), strategy, a.k, rrf_k, ev.retrieval_token_budget)?));
    }
    let est: Vec<u64> = built.iter().map(|b| b.as_ref().map(|b| util::estimate_tokens(instruction) + util::estimate_tokens(&b.evidence)).unwrap_or(0)).collect();
    let runnable = built.iter().filter(|b| b.is_some()).count().min(max_cases);
    let reasons = gate_reasons(ctx);
    let plan = json!({
        "mode": a.mode, "strategy": strategy.name(), "k": a.k, "model": ev.model, "provider": ctx.config.provider.kind,
        "dataset_id": ds.dataset_id, "snapshot_id": snap.snapshot_id,
        "cases": ds.cases.len(), "would_evaluate": runnable, "max_cases": max_cases,
        "estimated_input_tokens_total": built.iter().zip(est.iter()).filter(|(b, _)| b.is_some()).take(max_cases).map(|(_, e)| *e).sum::<u64>(),
        "max_output_tokens_per_case": ev.max_output_tokens,
        "retrieval_token_budget": ev.retrieval_token_budget,
        "blocked": !reasons.is_empty(), "blocked_reasons": reasons,
        "model_calls": 0,
    });
    if a.dry_run {
        return Ok(json!({"status": "dry_run", "plan": plan}));
    }
    if !reasons.is_empty() {
        crate::bail_code!(Code::PolicyBlocked, "evaluation blocked (no provider call made): {}. Use --dry-run to see the plan.", reasons.join("; "));
    }
    let Some(out) = a.out.clone() else {
        crate::bail_code!(Code::Usage, "--out PATH is required for a non-dry-run evaluation");
    };
    let prov = provider::select(ctx, &ev.model)?;
    let run_id = util::new_id("run");
    let started = Instant::now();
    let mut rows = Vec::new();
    let mut evaluated = 0usize;
    let mut input_used = 0u64;
    let mut calls = 0usize;
    for (i, (c, lab)) in ds.cases.iter().zip(labels.iter()).enumerate() {
        let mut row = Map::new();
        row.insert("case_id".into(), json!(c.case_id));
        row.insert("split".into(), json!(c.split));
        row.insert("task_type".into(), json!(c.task_type));
        row.insert("answerable".into(), json!(c.answerable));
        row.insert("critical".into(), json!(c.critical));
        row.insert("query_hash".into(), json!(util::short_hash(c.query.as_bytes(), 16)));
        let Some(b) = &built[i] else {
            row.insert("status".into(), json!("unavailable"));
            rows.push(Value::Object(row));
            continue;
        };
        row.insert("context_tokens".into(), json!(b.context_tokens));
        row.insert("context_lines".into(), json!(b.lines));
        row.insert("hops".into(), json!(if a.mode == "none" { 0 } else { 1 }));
        if evaluated >= max_cases {
            row.insert("status".into(), json!("not_run"));
            row.insert("reason".into(), json!("evaluation.max_cases cap"));
            rows.push(Value::Object(row));
            continue;
        }
        evaluated += 1;
        if ev.max_total_input_tokens > 0 && input_used + est[i] > ev.max_total_input_tokens {
            row.insert("status".into(), json!("budget_blocked"));
            row.insert("reason".into(), json!("evaluation.max_total_input_tokens run cap"));
            rows.push(Value::Object(row));
            continue;
        }
        let job = format!("eval:{run_id}:{}", c.case_id);
        let resv = match budget::reserve(ctx, &project.project_id, &job, &ev.model, est[i] as i64, ev.max_output_tokens as i64) {
            Ok(r) => r,
            Err(e) if code_of(&e) == Code::BudgetBlocked => {
                row.insert("status".into(), json!("budget_blocked"));
                row.insert("reason".into(), json!(util::truncate_utf8(&e.to_string(), 200)));
                rows.push(Value::Object(row));
                continue;
            }
            Err(e) => return Err(e),
        };
        input_used += est[i];
        let t = Instant::now();
        calls += 1;
        let resp = prov.invoke(&Request { job_id: &job, job_type: "evaluate", model: &ev.model, instruction, evidence: &b.evidence, max_output_tokens: ev.max_output_tokens });
        row.insert("wall_ms".into(), json!(round6(t.elapsed().as_secs_f64() * 1000.0)));
        let resp = match resp {
            Ok(r) => r,
            Err(ProviderError::Retryable(m)) => {
                budget::release(ctx, &job, "provider reported retryable error before processing")?;
                row.insert("status".into(), json!("error"));
                row.insert("reason".into(), json!(format!("retryable (not retried in evaluation): {}", util::truncate_utf8(&m, 160))));
                rows.push(Value::Object(row));
                continue;
            }
            Err(e) => {
                budget::mark_uncertain(ctx, &job, "evaluation provider outcome unknown")?;
                row.insert("status".into(), json!("uncertain"));
                row.insert("reason".into(), json!(util::truncate_utf8(&e.to_string(), 160)));
                rows.push(Value::Object(row));
                continue;
            }
        };
        let usage_state = budget::settle(ctx, &job, resp.usage.as_ref(), "evaluation case completed")?;
        row.insert("usage".into(), json!({"state": usage_state, "observed": resp.usage.as_ref().map(usage_json), "reserved_input": resv.reserved_input, "reserved_output": resv.reserved_output, "resolved_model": resp.resolved_model}));
        if let Err(m) = provider::model_matches(ctx, resp.resolved_model.as_deref()) {
            row.insert("status".into(), json!("error"));
            row.insert("reason".into(), json!(format!("model_mismatch: {m}")));
            rows.push(Value::Object(row));
            continue;
        }
        match parse_answer(&resp.text) {
            Err(m) => {
                row.insert("status".into(), json!("invalid_output"));
                row.insert("reason".into(), json!(util::truncate_utf8(&m, 160)));
            }
            Ok(ans) => {
                row.insert("status".into(), json!("ok"));
                row.extend(grade(c, lab, b, &ans));
                if ctx.config.export.allow_query_text {
                    row.insert("answer".into(), json!(ans.answer));
                }
            }
        }
        rows.push(Value::Object(row));
    }
    let metrics = aggregate_eval(&rows);
    let mut manifest = json!({
        "schema_version": replay::RUN_SCHEMA_VERSION,
        "run_id": run_id,
        "kind": "evaluate",
        "mode": a.mode,
        "created_at": util::now_ts(),
        "code_version": util::CODE_VERSION,
        "prompt_version": provider::EVALUATE_PROMPT_VERSION,
        "dataset": {"dataset_id": ds.dataset_id, "digest": ds.digest, "case_count": ds.cases.len(), "manifest_present": ds.manifest.is_some()},
        "snapshot": {"snapshot_id": snap.snapshot_id, "cutoff_rowid": snap.cutoff_rowid, "corpus_digest": snap.corpus_digest, "generation_id": snap.generation_id},
        "strategy": strategy.name(),
        "k": a.k,
        "model": {"requested": ev.model, "provider": prov.name()},
        "budget": {"retrieval_token_budget": ev.retrieval_token_budget, "max_output_tokens": ev.max_output_tokens, "max_cases": max_cases, "max_total_input_tokens": ev.max_total_input_tokens},
        "max_hops_executed": if a.mode == "none" { 0 } else { 1 },
        "case_order": "case_id ascending (recorded; no shuffling)",
        "model_calls": calls,
        "answers_stored": ctx.config.export.allow_query_text,
        "limitations": EVAL_LIMITATIONS,
        "elapsed_ms": round6(started.elapsed().as_secs_f64() * 1000.0),
    });
    let report = eval_report(&manifest, &metrics, &rows);
    let mut files: Vec<(&str, Vec<u8>)> = vec![
        ("case_results.jsonl", replay::jsonl(&rows)),
        ("metrics.json", replay::pretty(&json!({"schema_version": replay::RUN_SCHEMA_VERSION, "run_id": run_id, "metrics": metrics}))),
        ("report.md", report.into_bytes()),
    ];
    let mut idx = BTreeMap::new();
    for (n, bytes) in &files {
        idx.insert(n.to_string(), json!({"bytes": bytes.len(), "blake3": util::hash_hex(bytes)}));
    }
    manifest["files"] = json!(idx);
    files.push(("run_manifest.json", replay::pretty(&manifest)));
    drop(db);
    replay::publish_run(&out, &files, a.force)?;
    replay::record_run(project, &run_id, "evaluate", Some(&ds as &Dataset), Some(&snap.snapshot_id), Some(strategy.name()), Some(&a.mode), Some(a.k), &metrics, &manifest, &rows, "completed")?;
    Ok(json!({"run_id": run_id, "out": util::absolutize(&out)?.display().to_string(), "mode": a.mode, "model_calls": calls, "overall": metrics["overall"]}))
}

fn usage_json(u: &UsageObs) -> Value {
    json!({"input": u.input, "output": u.output, "cache_read": u.cache_read, "cache_write": u.cache_write, "schema": u.schema})
}

fn eval_report(manifest: &Value, metrics: &Value, rows: &[Value]) -> String {
    let mut s = format!(
        "# CCMEM task evaluation {}\n\n- mode: `{}`  model: `{}` via `{}`\n- snapshot: `{}`  dataset: `{}`\n- model calls: {}\n\n## Overall\n\n| metric | value | n |\n|---|---|---|\n",
        manifest["run_id"].as_str().unwrap_or(""),
        manifest["mode"].as_str().unwrap_or(""),
        manifest["model"]["requested"].as_str().unwrap_or(""),
        manifest["model"]["provider"].as_str().unwrap_or(""),
        manifest["snapshot"]["snapshot_id"].as_str().unwrap_or(""),
        manifest["dataset"]["dataset_id"].as_str().unwrap_or(""),
        manifest["model_calls"]
    );
    if let Some(o) = metrics["overall"].as_object() {
        for (k, v) in o {
            s.push_str(&format!("| {k} | {} | {} |\n", v["value"], v["denominator"]));
        }
    }
    s.push_str("\n## Cases\n\n| case | status | pass | coverage | cited |\n|---|---|---|---|---|\n");
    for r in rows {
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            r["case_id"].as_str().unwrap_or(""),
            r["status"].as_str().unwrap_or(""),
            r.get("pass").map(|v| v.to_string()).unwrap_or("-".into()),
            r.get("evidence_coverage").map(|v| v.to_string()).unwrap_or("-".into()),
            r.get("cited_ids").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0)
        ));
    }
    s.push_str("\n## Limitations\n\n");
    for l in EVAL_LIMITATIONS {
        s.push_str(&format!("- {l}\n"));
    }
    s
}
