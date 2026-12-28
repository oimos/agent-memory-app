//! Machine-readable improvement export (spec §8).
//!
//! Safety model: every exported value is built from an explicit allowlist at this boundary.
//! Free text (queries, snippets, statements, topics, feedback reasons, paths, config strings,
//! error messages) is never copied into the safe profile. Identifiers that could correlate to
//! content are replaced by project-keyed aliases (not anonymization). Files are written to a
//! private staging directory, validated against bundled schemas, then published by rename.
use crate::aggregates;
use crate::analytics::{self, Window, count};
use crate::app::Ctx;
use crate::error::Code;
use crate::registry::Project;
use crate::schema;
use crate::store::ProjectDb;
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const BUNDLE_SCHEMA_VERSION: &str = "1.0.0";
const WARNING: &str = "Safe metadata only. Hashes/aliases are not anonymization and metadata may still be confidential. Inspect before any transfer; ccmem never uploads.";

pub struct ExportArgs {
    pub profile: String,
    pub out: PathBuf,
    pub days: Option<u32>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub format: Option<String>,
    pub include_query_text: bool,
    pub dry_run: bool,
    pub yes: bool,
}

pub struct Aliaser {
    key: [u8; 32],
}
impl Aliaser {
    fn alias(&self, prefix: &str, id: &str) -> String {
        let h = util::keyed_hash(&self.key, format!("export-alias:{prefix}:{id}").as_bytes());
        format!("{prefix}-{}", &h[..12])
    }
}

/// Lowercase identifier-like strings from code enums; anything else becomes "other".
fn token(s: Option<&str>) -> Option<String> {
    s.map(|s| if !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-.".contains(&b)) { s.to_string() } else { "other".to_string() })
}

fn one_of(s: &str, allowed: &[&str]) -> String {
    if allowed.contains(&s) { s.to_string() } else { "other".to_string() }
}

fn is_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    (s.len() == 10 || (20..=30).contains(&s.len()))
        && b.len() >= 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[7] == b'-'
        && s.bytes().all(|c| c.is_ascii_digit() || b"-:.TZ+".contains(&c))
}

/// Keys whose values are free text or locations and are always dropped from aggregates.
const DROP_KEYS: &[&str] = &[
    "query_text",
    "topic",
    "statement",
    "snippet",
    "text",
    "path",
    "paths",
    "settings_path",
    "plist_path",
    "note",
    "measurement_note",
    "field_semantics",
    "definition",
    "reason",
    "reason_text",
    "message",
    "hypothesis",
    "proposal",
    "risk",
    "signal",
    "manifest",
    "filters",
    "full_verify",
    "resource_note",
    "company_quota",
    "unknown",
    "command",
    "raw_policy",
];

/// Recursive allowlist scrub for aggregate JSON: numbers/bools/null kept; strings kept only if
/// identifier-like (lowercase) or timestamps; object keys must be identifier-like.
fn scrub(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut m = Map::new();
            for (k, x) in o {
                if DROP_KEYS.contains(&k.as_str()) {
                    continue;
                }
                let key = token(Some(k)).unwrap_or_default();
                let key = if key == "other" && k != "other" { format!("redacted_key_{}", m.len()) } else { key };
                m.insert(key, scrub(x));
            }
            Value::Object(m)
        }
        Value::Array(a) => Value::Array(a.iter().map(scrub).collect()),
        Value::String(s) if is_timestamp(s) => v.clone(),
        Value::String(s) => json!(token(Some(s)).unwrap()),
        _ => v.clone(),
    }
}

fn aggregate(name: &str, w: &Window, definitions: Value, data: Value) -> Value {
    json!({"schema": name, "schema_version": 1, "period": w.json(), "definitions": definitions, "data": scrub(&data)})
}

fn reject_unsafe_out(ctx: &Ctx, out: &Path) -> Result<PathBuf> {
    let abs = util::absolutize(out)?;
    if std::fs::symlink_metadata(&abs).is_ok() {
        crate::bail_code!(Code::Conflict, "output already exists; choose a new path (no overwrite)");
    }
    let parent = abs.parent().context("output has no parent")?;
    let pmeta = std::fs::metadata(parent).map_err(|_| crate::error::app_err(Code::Usage, "output parent directory does not exist"))?;
    if !pmeta.is_dir() {
        crate::bail_code!(Code::Usage, "output parent is not a directory");
    }
    let canon_parent = std::fs::canonicalize(parent)?;
    let canon_root = std::fs::canonicalize(&ctx.root).unwrap_or(ctx.root.clone());
    if canon_parent.starts_with(&canon_root) {
        crate::bail_code!(Code::PolicyBlocked, "refusing to export inside the ccmem data root");
    }
    for d in ctx.config.claude_dirs().unwrap_or_default() {
        let d = std::fs::canonicalize(&d).unwrap_or(d);
        if canon_parent.starts_with(&d) {
            crate::bail_code!(Code::PolicyBlocked, "refusing to export inside a Claude source directory (would be re-ingested)");
        }
    }
    Ok(canon_parent.join(abs.file_name().context("output has no file name")?))
}

fn window_for(a: &ExportArgs) -> Result<Window> {
    window_days(a.days, a.since.as_deref(), a.until.as_deref())
}

/// `--days N` (default 30, ending now) or an explicit `--since/--until` window.
pub fn window_days(days: Option<u32>, since: Option<&str>, until: Option<&str>) -> Result<Window> {
    if since.is_some() || until.is_some() {
        if days.is_some() {
            crate::bail_code!(Code::Usage, "use either --days or --since/--until");
        }
        return Window::parse(since, until);
    }
    let days = days.unwrap_or(30);
    if days == 0 || days > 3650 {
        crate::bail_code!(Code::Usage, "--days must be 1..=3650");
    }
    let end = util::now();
    let start = end - chrono::Duration::days(days as i64);
    Ok(Window { from: util::ts(start), to: util::ts(end) })
}

struct Staged {
    dir: PathBuf,
    files: Vec<Value>,
}

impl Staged {
    fn write(&mut self, rel: &str, schema_name: &str, bytes: &[u8], records: Option<usize>) -> Result<()> {
        let p = self.dir.join(rel);
        if let Some(par) = p.parent() {
            util::create_private_dir(par)?;
        }
        let mut f = util::create_new_private(&p)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        self.files.push(json!({"path": rel, "schema": schema_name, "bytes": bytes.len(), "blake3": util::hash_hex(bytes), "records": records}));
        Ok(())
    }
    fn json(&mut self, rel: &str, schema_name: &str, v: &Value) -> Result<()> {
        let s = schema::get(schema_name)?;
        let errs = schema::validate(&s, v);
        if !errs.is_empty() {
            crate::bail_code!(Code::Integrity, "{rel} failed schema {schema_name}: {}", errs.join("; "));
        }
        let mut b = serde_json::to_vec_pretty(v)?;
        b.push(b'\n');
        self.write(rel, schema_name, &b, None)
    }
    fn jsonl(&mut self, rel: &str, schema_name: &str, rows: &[Value]) -> Result<()> {
        let s = schema::get(schema_name)?;
        let mut b = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let errs = schema::validate(&s, r);
            if !errs.is_empty() {
                crate::bail_code!(Code::Integrity, "{rel} row {i} failed schema {schema_name}: {}", errs.join("; "));
            }
            serde_json::to_writer(&mut b, r)?;
            b.push(b'\n');
        }
        self.write(rel, schema_name, &b, Some(rows.len()))
    }
}

pub fn trace_rows(c: &Connection, al: &Aliaser, w: &Window, include_query_text: bool) -> Result<Vec<Value>> {
    let mut st = c.prepare(
        "SELECT op_id, trace_id, session_id, correlation, actor, command, strategy, index_generation, derived_generation, ts, query_hash, query_text,
                result_count, returned_bytes, estimated_tokens, truncated, freshness, elapsed_ms, status, error_class, outcome,
                (SELECT group_concat(f.rating) FROM feedback f WHERE f.trace_id=retrieval_ops.trace_id)
         FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 ORDER BY ts, op_id",
    )?;
    let mut hits = c.prepare("SELECT event_id FROM retrieval_hits WHERE op_id=?1 AND event_id IS NOT NULL ORDER BY rank LIMIT 50")?;
    let mut rows = Vec::new();
    let raw: Vec<_> = st
        .query_map(params![w.from, w.to], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, Option<String>>(11)?,
                (r.get::<_, i64>(12)?, r.get::<_, i64>(13)?, r.get::<_, i64>(14)?, r.get::<_, i64>(15)? != 0),
                (r.get::<_, Option<String>>(16)?, r.get::<_, Option<f64>>(17)?, r.get::<_, String>(18)?, r.get::<_, Option<String>>(19)?, r.get::<_, String>(20)?),
                r.get::<_, Option<String>>(21)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (op_id, trace_id, sid, corr, actor, cmd, strat, igen, dgen, ts, qh, qt, (rc, rb, et, tr), (fresh, el, status, ec, outcome), fb) in raw {
        let evs: Vec<String> = hits.query_map([&op_id], |r| r.get::<_, String>(0))?.filter_map(|x| x.ok()).map(|e| al.alias("e", &e)).collect();
        let operation = one_of(&cmd, &["search", "read", "context", "remember"]);
        let access_kind = if evs.is_empty() {
            "none"
        } else if operation == "read" {
            "read_target"
        } else {
            "returned_hits"
        };
        rows.push(json!({
            "schema_version": 1,
            "trace_id": trace_id,
            "op_id": op_id,
            "session_alias": sid.map(|s| al.alias("s", &s)),
            "prompt_alias": null,
            "correlation": token(Some(&corr)),
            "actor": one_of(&actor, &["agent", "human", "unknown", "system"]),
            "operation": operation,
            "strategy": token(strat.as_deref()),
            "index_generation": token(igen.as_deref()),
            "derived_generation": token(dgen.as_deref()),
            "timestamp": ts,
            "query_hash": qh.map(|h| h[..h.len().min(16)].to_string()),
            "query_text": if include_query_text { qt } else { None },
            "result_count": rc.max(0),
            "access_kind": access_kind,
            "accessed_event_aliases": evs,
            "elapsed_ms": el,
            "returned_bytes": rb.max(0),
            "estimated_tokens": et.max(0),
            "truncated": tr,
            "freshness": token(fresh.as_deref()),
            "status": token(Some(&status)),
            "error_class": token(ec.as_deref()),
            "outcome": token(Some(&outcome)),
            "feedback": fb.map(|s| s.split(',').map(|r| one_of(r, &["useful", "not-useful", "incorrect"])).filter(|r| r != "other").collect::<Vec<_>>()).unwrap_or_default(),
        }));
    }
    Ok(rows)
}

fn feedback_rows(c: &Connection, w: &Window) -> Result<Vec<Value>> {
    let rows: Vec<Value> = c
        .prepare("SELECT trace_id, rating, reason_category, actor, ts FROM feedback WHERE ts >= ?1 AND ts < ?2 ORDER BY ts, feedback_id")?
        .query_map(params![w.from, w.to], |r| {
            Ok(json!({"schema_version": 1, "trace_id": r.get::<_, String>(0)?, "rating": one_of(&r.get::<_, String>(1)?, &["useful", "not-useful", "incorrect"]),
                "reason_category": token(r.get::<_, Option<String>>(2)?.as_deref()), "actor": one_of(&r.get::<_, String>(3)?, &["agent", "human", "unknown", "system"]),
                "ts": r.get::<_, String>(4)?, "reason_text_included": false}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows.into_iter().filter(|r| r["rating"] != "other").collect())
}

fn change_rows(c: &Connection, w: &Window) -> Result<Vec<Value>> {
    Ok(c.prepare("SELECT ts, kind, target, actor FROM change_log WHERE ts >= ?1 AND ts < ?2 ORDER BY ts, change_id")?
        .query_map(params![w.from, w.to], |r| {
            Ok(json!({"schema_version": 1, "ts": r.get::<_, String>(0)?, "kind": token(Some(&r.get::<_, String>(1)?)), "target": token(Some(&r.get::<_, String>(2)?)),
                "actor": token(Some(&r.get::<_, String>(3)?)), "values_included": false}))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn numeric_only(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .filter_map(|(k, x)| {
                    let x = numeric_only(x);
                    let keep = !(x.is_null() || x.as_object().is_some_and(|m| m.is_empty()));
                    (keep && token(Some(k)).as_deref() == Some(k.as_str())).then(|| (k.clone(), x))
                })
                .collect(),
        ),
        Value::Number(_) | Value::Bool(_) => v.clone(),
        _ => Value::Null,
    }
}

fn eval_rows(c: &Connection, w: &Window) -> Result<Vec<Value>> {
    let runs: Vec<(String, String, String, String, Option<String>, Option<i64>, Option<String>, String)> = c
        .prepare("SELECT run_id, kind, created_at, status, strategy, k, dataset_digest, metrics FROM eval_runs WHERE created_at >= ?1 AND created_at < ?2 ORDER BY created_at, run_id")?
        .query_map(params![w.from, w.to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (run_id, kind, created, status, strat, k, digest, metrics) in runs {
        let cases: Vec<String> = c
            .prepare("SELECT case_id FROM eval_cases WHERE run_id=?1 ORDER BY case_id")?
            .query_map([&run_id], |r| r.get::<_, String>(0))?
            .filter_map(|x| x.ok())
            .map(|c| if c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) { c } else { "case-redacted".into() })
            .collect();
        let m = numeric_only(&serde_json::from_str::<Value>(&metrics).unwrap_or(Value::Null));
        out.push(json!({"schema_version": 1, "run_id": token(Some(&run_id)), "kind": token(Some(&kind)), "created_at": created, "status": token(Some(&status)),
            "strategy": token(strat.as_deref()), "k": k, "dataset_digest": digest.map(|d| d[..d.len().min(32)].to_string()),
            "metrics": if m.is_object() { m } else { json!({}) }, "case_ids": cases}));
    }
    Ok(out)
}

fn cache_usage(c: &Connection, al: &Aliaser, w: &Window, active: &str) -> Result<Value> {
    let wp: [&dyn rusqlite::ToSql; 2] = [&w.from, &w.to];
    let repeated: Vec<Value> = c
        .prepare(
            "SELECT h.event_id, count(*) n FROM retrieval_hits h JOIN retrieval_ops o ON o.op_id=h.op_id
             WHERE o.command='read' AND h.event_id IS NOT NULL AND o.ts >= ?1 AND o.ts < ?2 GROUP BY h.event_id HAVING n >= 2 ORDER BY n DESC, h.event_id LIMIT 20",
        )?
        .query_map(params![w.from, w.to], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .filter_map(|x| x.ok())
        .map(|(e, n)| json!({"event_alias": al.alias("e", &e), "explicit_reads": n}))
        .collect();
    Ok(json!({
        "inventory": {
            "active_items": count(c, "SELECT count(*) FROM memory_items WHERE generation_id IN (?1,'gen-manual') AND state='active'", &[&active])?,
            "working_sets": count(c, "SELECT count(*) FROM working_sets WHERE generation_id=?1", &[&active])?,
            "working_set_estimated_tokens": count(c, "SELECT coalesce(sum(estimated_tokens),0) FROM working_sets WHERE generation_id=?1", &[&active])?,
        },
        "bootstrap_injections": c.query_row("SELECT count(*), coalesce(sum(bytes),0), coalesce(sum(estimated_tokens),0) FROM injections WHERE ts >= ?1 AND ts < ?2", wp, |r| {
            Ok(json!({"count": r.get::<_, i64>(0)?, "bytes": r.get::<_, i64>(1)?, "estimated_tokens": r.get::<_, i64>(2)?}))
        })?,
        "explicit_context_reads": count(c, "SELECT count(*) FROM retrieval_ops WHERE command='context' AND ts >= ?1 AND ts < ?2", &wp)?,
        "stale_or_superseded_items": analytics::group(c, "SELECT state, count(*) FROM memory_items WHERE state!='active' GROUP BY state ORDER BY state", &[])?,
        "promotion_candidates_repeated_reads": repeated,
    }))
}

fn memory_inventory(c: &Connection) -> Result<Value> {
    let gens: Vec<Value> = c
        .prepare("SELECT generation_id, kind, status, created_at, activated_at, (SELECT count(*) FROM memory_items m WHERE m.generation_id=g.generation_id) FROM derived_generations g ORDER BY created_at, generation_id LIMIT 200")?
        .query_map([], |r| {
            Ok(json!({"generation_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "status": r.get::<_, String>(2)?, "created_at": r.get::<_, String>(3)?,
                "activated_at": r.get::<_, Option<String>>(4)?, "items": r.get::<_, i64>(5)?}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({
        "items_by_status": analytics::group(c, "SELECT status, count(*) FROM memory_items GROUP BY status ORDER BY status", &[])?,
        "items_by_kind": analytics::group(c, "SELECT kind, count(*) FROM memory_items GROUP BY kind ORDER BY kind", &[])?,
        "items_by_origin": analytics::group(c, "SELECT origin, count(*) FROM memory_items GROUP BY origin ORDER BY origin", &[])?,
        "statement_chars": analytics::dist(c, "SELECT length(statement) FROM memory_items", &[])?,
        "summaries": count(c, "SELECT count(*) FROM summaries", &[])?,
        "evidence_links": count(c, "SELECT count(*) FROM evidence_links", &[])?,
        "topics": count(c, "SELECT count(DISTINCT topic) FROM memory_items WHERE topic IS NOT NULL", &[])?,
        "generations": gens,
        "active_generation": c.query_row("SELECT value FROM project_meta WHERE key='active_generation'", [], |r| r.get::<_, String>(0)).unwrap_or_else(|_| "gen-0".into()),
    }))
}

fn config_snapshot(ctx: &Ctx) -> Value {
    // Only numbers/bools and identifier-like strings survive scrub; paths/free strings are dropped.
    json!({
        "application_version": env!("CARGO_PKG_VERSION"),
        "config_hash": ctx.config.hash(),
        "estimation_method": util::ESTIMATION_METHOD,
        "config": ctx.config.safe_json(),
    })
}

fn usage_coverage(tok: &Value) -> &'static str {
    let cov = &tok["interactive_observed"]["coverage"];
    let (a, w) = (cov["assistant_events"].as_i64().unwrap_or(0), cov["assistant_events_with_usage"].as_i64().unwrap_or(0));
    if w == 0 {
        "none"
    } else if w >= a {
        "full"
    } else {
        "partial"
    }
}

fn fmt_opt(v: &Value) -> String {
    match v {
        Value::Null => "null (unavailable)".into(),
        Value::Number(n) => n.as_f64().map(|f| if f.fract() == 0.0 { format!("{}", f as i64) } else { format!("{f:.3}") }).unwrap_or_default(),
        other => other.to_string(),
    }
}

/// Deterministic rule-based investigation candidates (not causal conclusions).
fn rules(metrics: &Value, health: &Value, tok: &Value, traces: usize, feedback: usize) -> Vec<String> {
    let mut out = Vec::new();
    let z = &metrics["data"]["retrieval"]["zero_result"];
    if let (Some(rate), Some(n)) = (z["rate"].as_f64(), z["searches"].as_i64())
        && n >= 5
        && rate > 0.2
    {
        out.push(format!("zero_result_rate {rate:.2} over {n} searches > 0.20: inspect query hashes in retrieval_traces.jsonl (operation=search, result_count=0); consider trigram/identifier tokenization candidates"));
    }
    if let Some(p95) = metrics["data"]["retrieval"]["latency_ms"]["p95"].as_f64()
        && p95 > 200.0
    {
        out.push(format!("retrieval latency p95 {p95:.1} ms > 200 ms: check pending_index and returned_bytes distribution"));
    }
    let tr = &metrics["data"]["retrieval"]["returned_tokens_estimated"];
    if let Some(m) = tr["p95"].as_f64()
        && m > 1500.0
    {
        out.push(format!("returned estimated tokens p95 {m:.0} > 1500: candidate snippet/limit reduction (measure with replay)"));
    }
    let gaps = health["data"]["coverage_gaps"].as_object().map(|o| o.values().filter_map(|v| v.as_i64()).sum::<i64>()).unwrap_or(0);
    if gaps > 0 {
        out.push(format!("{gaps} unresolved coverage gaps: see system_health.json coverage_gaps (pre_enrollment gaps are expected unless imported)"));
    }
    if health["data"]["pending_index"].as_i64().unwrap_or(0) > 0 {
        out.push("pending index entries > 0: run `ccmem sync` / check index errors".into());
    }
    let errs: i64 = health["data"]["recent_sync_runs"].as_array().map(|a| a.iter().filter_map(|r| r["errors"].as_i64()).sum()).unwrap_or(0);
    if errs > 0 {
        out.push(format!("{errs} sync errors in recent runs: see system_health.json recent_sync_runs.error_class"));
    }
    if usage_coverage(tok) != "full" {
        out.push("usage fields incomplete: token_usage.json reports missing/unknown; do not infer totals".into());
    }
    if traces > 0 && feedback == 0 {
        out.push("no explicit feedback in period: outcomes are unknown; collect `ccmem feedback` before judging retrieval quality".into());
    }
    if out.is_empty() {
        out.push("no rule-based candidates triggered; this does not imply quality — run replay on a labeled dataset".into());
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn summary_md(p: &Project, w: &Window, cfg_hash: &str, files: &[Value], metrics: &Value, health: &Value, tok: &Value, traces: usize, feedback: usize, profile: &str) -> String {
    let r = &metrics["data"]["retrieval"];
    let mut s = String::new();
    s.push_str("# CCMEM improvement bundle — summary\n\n");
    s.push_str(&format!("- project_alias: {}\n- profile: {profile} (safe metadata; no raw content, paths or query text)\n- period (UTC): {} → {} (end exclusive)\n- config_hash: {cfg_hash}\n- estimation: {} (estimates, not billing)\n\n", p.alias, w.from, w.to, util::ESTIMATION_METHOD));
    s.push_str("## Key metrics\n\n| metric | value | n |\n|---|---|---|\n");
    let z = &r["zero_result"];
    s.push_str(&format!("| search zero-result rate (not accuracy) | {} | {} |\n", fmt_opt(&z["rate"]), fmt_opt(&z["searches"])));
    s.push_str(&format!("| retrieval latency p50 / p95 ms | {} / {} | {} |\n", fmt_opt(&r["latency_ms"]["p50"]), fmt_opt(&r["latency_ms"]["p95"]), fmt_opt(&r["latency_ms"]["n"])));
    s.push_str(&format!(
        "| returned est. tokens p50 / p95 | {} / {} | {} |\n",
        fmt_opt(&r["returned_tokens_estimated"]["p50"]),
        fmt_opt(&r["returned_tokens_estimated"]["p95"]),
        fmt_opt(&r["returned_tokens_estimated"]["n"])
    ));
    s.push_str(&format!("| trace rows / feedback rows | {traces} / {feedback} | |\n"));
    s.push_str(&format!("| usage field coverage | {} | |\n", usage_coverage(tok)));
    s.push_str(&format!("| sync wall ms p95 | {} | {} |\n\n", fmt_opt(&health["data"]["sync_wall_ms"]["p95"]), fmt_opt(&health["data"]["sync_wall_ms"]["n"])));
    s.push_str("## Rule-based investigation candidates (hypotheses, not conclusions)\n\n");
    for x in rules(metrics, health, tok, traces, feedback) {
        s.push_str(&format!("- {x}\n"));
    }
    s.push_str("\n## Missing / unknown data\n\n- outcome is `unknown` unless explicit feedback or evaluation exists\n- company quota/remaining balance: not observed\n- hop counts only for explicitly correlated traces\n- null means unavailable, never zero\n\n");
    s.push_str("## File map\n\n| file | schema | records | bytes |\n|---|---|---|---|\n");
    for f in files {
        s.push_str(&format!("| {} | {} | {} | {} |\n", f["path"].as_str().unwrap_or(""), f["schema"].as_str().unwrap_or(""), fmt_opt(&f["records"]), f["bytes"]));
    }
    s.push_str("\n## How to analyze safely\n\n1. Read manifest.json and this summary first; then metrics.json.\n2. Inspect JSONL with deterministic tools (e.g. `jq -c 'select(.operation==\"search\" and .result_count==0)' retrieval_traces.jsonl | wc -l`), not by loading whole files into a model.\n3. Separate observed facts, hypotheses, unknowns and privacy limits.\n4. Propose small candidates with metric, test, trade-off, risk and rollback; validate with `ccmem replay` before any activation. Do not edit live settings without user approval.\n");
    s
}

pub fn export(ctx: &Ctx, project: &Project, a: &ExportArgs) -> Result<Value> {
    match a.profile.as_str() {
        "improvement" | "replay" => {}
        "retrieval" => return export_retrieval(ctx, project, a),
        other => crate::bail_code!(Code::Usage, "unknown profile {other:?} (improvement|retrieval|replay)"),
    }
    if a.include_query_text && a.profile != "replay" {
        crate::bail_code!(Code::Usage, "--include-query-text is only valid with --profile replay");
    }
    let replay = a.profile == "replay";
    if replay {
        if !a.include_query_text {
            crate::bail_code!(Code::Usage, "--profile replay requires --include-query-text (explicit)");
        }
        if !(ctx.config.export.allow_query_text && project.policy.allow_query_text_export) {
            crate::bail_code!(Code::PolicyBlocked, "query text export denied by policy (export.allow_query_text and project policy must both allow it)");
        }
    }
    let w = window_for(a)?;
    let out = reject_unsafe_out(ctx, &a.out)?;
    let db = aggregates::snapshot(project)?;
    let c = &db.conn;
    let al = Aliaser { key: db.telemetry_key()? };
    let active = db.active_generation()?;

    if replay {
        let rows: Vec<Value> = c
            .prepare("SELECT op_id, ts, query_text, strategy FROM retrieval_ops WHERE command='search' AND query_text IS NOT NULL AND ts >= ?1 AND ts < ?2 ORDER BY ts, op_id")?
            .query_map(params![w.from, w.to], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)))?
            .filter_map(|x| x.ok())
            .map(|(op, ts, q, st)| {
                let ev: Vec<String> = c
                    .prepare("SELECT event_id FROM retrieval_hits WHERE op_id=?1 AND event_id IS NOT NULL ORDER BY rank LIMIT 50")
                    .and_then(|mut s| s.query_map([&op], |r| r.get::<_, String>(0)).map(|it| it.filter_map(|x| x.ok()).collect()))
                    .unwrap_or_default();
                json!({"schema_version": 1, "op_id": op, "timestamp": ts, "query_text": q, "strategy": token(st.as_deref()), "filters_included": false, "returned_event_ids": ev})
            })
            .collect();
        let preview = json!({"profile": "replay", "dry_run": a.dry_run, "queries": rows.len(), "query_text_captured": ctx.config.telemetry.capture_query_text,
            "warning": "replay_dataset.jsonl contains plain query text and local event IDs; keep local"});
        if a.dry_run {
            return Ok(preview);
        }
        if !a.yes {
            crate::bail_code!(Code::ConfirmationRequired, "replay export includes query text; review --dry-run and pass --yes");
        }
        let mut st = stage(&out)?;
        st.jsonl("replay_dataset.jsonl", "replay-query-v1", &rows)?;
        let n = rows.len();
        return finish(ctx, project, c, &al, &w, &active, st, &out, "replay", Some(n), true);
    }

    let stats = analytics::stats_conn(c, project, &w)?;
    let retr = aggregates::retrieval(c, project, &w, 0, 1)?;
    let health = aggregates::health(ctx, c, project, &w)?;
    let tok = analytics::usage_conn(ctx, c, project, &w)?;
    let traces = trace_rows(c, &al, &w, false)?;
    let fb = feedback_rows(c, &w)?;
    if a.dry_run {
        return Ok(json!({"profile": "improvement", "dry_run": true, "period": w.json(), "trace_rows": traces.len(), "feedback_rows": fb.len(),
            "privacy": {"raw_content_included": false, "query_text_included": false, "paths_included": false}}));
    }
    let mut retr_data = retr.clone();
    if let Some(o) = retr_data.as_object_mut() {
        o.remove("ops");
        o.remove("next_cursor");
        o.remove("repeated_queries");
        o.remove("window");
    }
    let metrics = aggregate(
        "metrics-v1",
        &w,
        json!({
            "zero_result.rate": "search ops with status ok and result_count 0 / search ops with status ok; null when no searches; not accuracy",
            "latency_ms": "elapsed time of ccmem retrieval commands (ms); p50/p95/p99 with n",
            "returned_tokens_estimated": format!("{} estimate of returned text; not model input", util::ESTIMATION_METHOD),
            "hops_correlated_traces": "ops per trace among explicitly correlated traces only",
            "capture": "counts of captured records/events; events_in_window uses event timestamps (UTC)",
            "null": "unavailable/unobserved, never zero",
        }),
        json!({"capture": stats["capture"], "sync": stats["sync"], "retrieval": retr_data,
               "reconciliation": {"retrieval_ops_in_window": traces.len(), "feedback_in_window": fb.len()}}),
    );
    let mut st = stage(&out)?;
    let res = (|| -> Result<()> {
        st.json("metrics.json", "aggregate-v1", &metrics)?;
        st.jsonl("retrieval_traces.jsonl", "retrieval-trace-v1", &traces)?;
        st.json(
            "cache_usage.json",
            "aggregate-v1",
            &aggregate("cache_usage-v1", &w, json!({"promotion_candidates_repeated_reads": "events explicitly read >= 2 times (aliases)"}), cache_usage(c, &al, &w, &active)?),
        )?;
        st.json("token_usage.json", "aggregate-v1", &aggregate("token_usage-v1", &w, json!({
            "interactive_observed": "transcript usage fields per model; input_tokens excludes cache_read/cache_write (anthropic-message-usage-v1); fields are distinct categories and not summed",
            "observed_sum": "sum over observations that carried the field; null if none did",
            "missing_observations": "observations lacking the field (unknown, not zero)",
            "estimated": "ccmem-returned text estimates; not billing",
            "background_jobs": "budget ledger reservations attributed to this project's jobs",
        }), tok.clone()))?;
        st.json("memory_inventory.json", "aggregate-v1", &aggregate("memory_inventory-v1", &w, json!({"note": "counts only; no statements or topics"}), memory_inventory(c)?))?;
        st.json("system_health.json", "aggregate-v1", &aggregate("system_health-v1", &w, json!({"resource": "per-invocation getrusage of ccmem only"}), health.clone()))?;
        st.json(
            "config_snapshot.json",
            "aggregate-v1",
            &aggregate("config_snapshot-v1", &w, json!({"config": "allowlisted non-secret values; free-form strings and paths are replaced by 'other' or dropped"}), config_snapshot(ctx)),
        )?;
        st.jsonl("evaluation_results.jsonl", "evaluation-result-v1", &eval_rows(c, &w)?)?;
        st.jsonl("feedback.jsonl", "feedback-v1", &fb)?;
        st.jsonl("changes.jsonl", "change-v1", &change_rows(c, &w)?)?;
        for (n, body) in schema::EXPORT_SCHEMAS {
            st.write(&format!("schemas/{n}.schema.json"), "json-schema-2020-12-subset", body.as_bytes(), None)?;
        }
        let md = summary_md(project, &w, &ctx.config.hash(), &st.files, &metrics, &aggregate("h", &w, json!({}), health.clone()), &tok, traces.len(), fb.len(), "improvement");
        st.write("summary.md", "summary-md-v1", md.as_bytes(), None)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&st.dir);
        return Err(e);
    }
    finish(ctx, project, c, &al, &w, &active, st, &out, "improvement", Some(traces.len()), false)
}

fn stage(out: &Path) -> Result<Staged> {
    let parent = out.parent().context("no parent")?;
    let dir = parent.join(format!(".ccmem-export-staging-{}", util::new_id("x")));
    std::fs::DirBuilder::new().mode_private().create(&dir).with_context(|| "create staging dir")?;
    Ok(Staged { dir, files: Vec::new() })
}

trait PrivateDir {
    fn mode_private(&mut self) -> &mut Self;
}
impl PrivateDir for std::fs::DirBuilder {
    fn mode_private(&mut self) -> &mut Self {
        use std::os::unix::fs::DirBuilderExt;
        self.mode(0o700)
    }
}

#[allow(clippy::too_many_arguments)]
fn finish(ctx: &Ctx, project: &Project, c: &Connection, _al: &Aliaser, w: &Window, active: &str, mut st: Staged, out: &Path, profile: &str, rows: Option<usize>, query_text: bool) -> Result<Value> {
    let tok = analytics::usage_conn(ctx, c, project, w)?;
    let corr_total = count(c, "SELECT count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2", &[&w.from, &w.to])?;
    let corr_explicit = count(c, "SELECT count(*) FROM retrieval_ops WHERE correlation IN ('explicit_trace_token','explicit_flag') AND ts >= ?1 AND ts < ?2", &[&w.from, &w.to])?;
    let user_version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let idx_gen: String = c.query_row("SELECT value FROM project_meta WHERE key='index_generation'", [], |r| r.get(0)).unwrap_or_else(|_| "idx-1".into());
    let export_id = util::new_id("export");
    let manifest = json!({
        "schema_version": BUNDLE_SCHEMA_VERSION,
        "export_id": export_id,
        "created_at": util::now_ts(),
        "profile": profile,
        "period": {"start": w.from, "end_exclusive": w.to, "timezone": "UTC", "display_timezone": ctx.config.budget.timezone},
        "project_alias": project.alias,
        "application_version": env!("CARGO_PKG_VERSION"),
        "db_schema_version": user_version,
        "index_generation": idx_gen,
        "active_generation": active,
        "config_hash": ctx.config.hash(),
        "privacy": {"profile": if query_text { "replay_query_text" } else { "safe_metadata" }, "raw_content_included": false, "query_text_included": query_text, "paths_included": false, "anonymized": false},
        "coverage": {
            "known_source_count": count(c, "SELECT count(*) FROM sources", &[])?,
            "missing_sources": count(c, "SELECT count(*) FROM sources WHERE coverage_state='source_missing'", &[])?,
            "trace_correlation": if corr_total == 0 || corr_explicit == 0 { "none" } else if corr_explicit == corr_total { "full" } else { "partial" },
            "usage_fields": usage_coverage(&tok),
        },
        "collection_mode": {"query_text_captured": ctx.config.telemetry.capture_query_text, "raw_feedback_text_captured": ctx.config.telemetry.capture_raw_feedback_text},
        "files": st.files,
        "warning": WARNING,
    });
    let errs = schema::validate(&schema::get("manifest-v1")?, &manifest);
    if !errs.is_empty() {
        let _ = std::fs::remove_dir_all(&st.dir);
        crate::bail_code!(Code::Integrity, "manifest failed schema: {}", errs.join("; "));
    }
    let mut b = serde_json::to_vec_pretty(&manifest)?;
    b.push(b'\n');
    let files_n = st.files.len();
    st.files = Vec::new();
    st.write("manifest.json", "manifest-v1", &b, None)?;
    // Re-verify hashes from disk before publishing.
    for f in manifest["files"].as_array().unwrap() {
        let p = st.dir.join(f["path"].as_str().unwrap());
        let data = std::fs::read(&p)?;
        if util::hash_hex(&data) != f["blake3"].as_str().unwrap() {
            let _ = std::fs::remove_dir_all(&st.dir);
            crate::bail_code!(Code::Integrity, "hash mismatch for {}", f["path"]);
        }
    }
    if std::fs::symlink_metadata(out).is_ok() {
        let _ = std::fs::remove_dir_all(&st.dir);
        crate::bail_code!(Code::Conflict, "output appeared during export; not overwriting");
    }
    util::failpoint("export_before_publish");
    if let Err(e) = util::failpoint_error("export_before_publish") {
        let _ = std::fs::remove_dir_all(&st.dir);
        return Err(e);
    }
    std::fs::rename(&st.dir, out)?;
    log_export(project, &export_id, profile, out, w, files_n + 1)?;
    Ok(json!({"export_id": export_id, "profile": profile, "out": out.display().to_string(), "files": files_n + 1, "rows": rows,
        "period": w.json(), "privacy": manifest["privacy"], "next_step": "read manifest.json and summary.md first"}))
}

fn log_export(project: &Project, id: &str, profile: &str, out: &Path, w: &Window, files: usize) -> Result<()> {
    let db = ProjectDb::open(project, 2000)?;
    db.conn.execute(
        "INSERT INTO exports_log(export_id, ts, profile, out_path, period_start, period_end, files) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![id, util::now_ts(), profile, out.display().to_string(), w.from, w.to, files as i64],
    )?;
    Ok(())
}

fn export_retrieval(ctx: &Ctx, project: &Project, a: &ExportArgs) -> Result<Value> {
    match a.format.as_deref() {
        None | Some("jsonl") => {}
        Some(f) => crate::bail_code!(Code::Usage, "retrieval profile supports --format jsonl only (got {f})"),
    }
    if a.include_query_text {
        crate::bail_code!(Code::Usage, "--include-query-text is only valid with --profile replay");
    }
    let w = window_for(a)?;
    let out = reject_unsafe_out(ctx, &a.out)?;
    let db = aggregates::snapshot(project)?;
    let al = Aliaser { key: db.telemetry_key()? };
    let rows = trace_rows(&db.conn, &al, &w, false)?;
    if a.dry_run {
        return Ok(json!({"profile": "retrieval", "dry_run": true, "rows": rows.len(), "period": w.json()}));
    }
    let s = schema::get("retrieval-trace-v1")?;
    let mut buf = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let e = schema::validate(&s, r);
        if !e.is_empty() {
            crate::bail_code!(Code::Integrity, "row {i} failed schema: {}", e.join("; "));
        }
        serde_json::to_writer(&mut buf, r)?;
        buf.push(b'\n');
    }
    let parent = out.parent().context("no parent")?;
    let mut tmp = tempfile::Builder::new().prefix(".ccmem-export-").permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600)).tempfile_in(parent)?;
    tmp.write_all(&buf)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&out).map_err(|e| crate::error::app_err(Code::Conflict, format!("not overwriting: {}", e.error)))?;
    let id = util::new_id("export");
    log_export(project, &id, "retrieval", &out, &w, 1)?;
    Ok(json!({"export_id": id, "profile": "retrieval", "out": out.display().to_string(), "rows": rows.len(), "blake3": util::hash_hex(&buf), "schema": "retrieval-trace-v1", "period": w.json()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_drops_free_text() {
        let v = json!({"query_text": "secret", "kinds": {"user_prompt": 3, "Bad Key sk-X": 1}, "s": "sk-test-SYNTHETIC-DO-NOT-EXPORT-0001", "ok": "current_for_known_sources", "t": "2026-10-01T00:00:00.000Z", "n": null});
        let s = scrub(&v);
        let txt = s.to_string();
        assert!(!txt.contains("secret") && !txt.contains("SYNTHETIC") && !txt.contains("Bad Key"));
        assert_eq!(s["ok"], "current_for_known_sources");
        assert_eq!(s["t"], "2026-10-01T00:00:00.000Z");
        assert!(s["n"].is_null());
    }

    #[test]
    fn token_rules() {
        assert_eq!(token(Some("hybrid-v1")).unwrap(), "hybrid-v1");
        assert_eq!(token(Some("/Users/x")).unwrap(), "other");
        assert_eq!(token(Some("Has Space")).unwrap(), "other");
        assert!(is_timestamp("2026-10-01"));
        assert!(!is_timestamp("2026-10-01 secret"));
    }
}
