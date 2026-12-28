//! Read-only, project-scoped aggregates shared by the dashboard API, the static report and
//! the improvement export (one logic implementation; spec §7.2 / §8).
//!
//! Invariants: never return filesystem paths, raw record bytes (unless project policy allows
//! raw reads and the caller asks), credentials or plain query text unless captured by policy.
//! Values that are not observed are `null`; distributions carry sample counts.
use crate::analytics::{Window, count, dist, group};
use crate::app::Ctx;
use crate::hooks;
use crate::registry::Project;
use crate::store::ProjectDb;
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub const MAX_PAGE: usize = 200;

/// Opaque offset cursor (`o<N>`). Invalid cursors are a usage error, not silently reset.
pub fn parse_cursor(c: Option<&str>) -> Result<usize> {
    match c {
        None | Some("") => Ok(0),
        Some(s) => s.strip_prefix('o').and_then(|n| n.parse::<usize>().ok()).filter(|n| *n <= 10_000_000).ok_or_else(|| crate::error::app_err(crate::error::Code::Usage, "invalid cursor")),
    }
}

fn next_cursor(offset: usize, limit: usize, got: usize) -> Value {
    if got >= limit { json!(format!("o{}", offset + limit)) } else { Value::Null }
}

fn wp(w: &Window) -> [&dyn rusqlite::ToSql; 2] {
    [&w.from, &w.to]
}

pub fn project_summary(p: &Project) -> Value {
    json!({"id": p.alias, "alias": p.alias, "state": p.state, "enrolled_at": p.enrolled_at, "retention_days": p.retention_days})
}

pub fn overview(c: &Connection, p: &Project, w: &Window) -> Result<Value> {
    let last_sync: Option<Value> = c
        .query_row("SELECT trigger, ended_at, freshness, records_captured FROM sync_runs ORDER BY started_at DESC LIMIT 1", [], |r| {
            Ok(json!({"trigger": r.get::<_, String>(0)?, "ended_at": r.get::<_, Option<String>>(1)?, "freshness": r.get::<_, String>(2)?, "records_captured": r.get::<_, i64>(3)?}))
        })
        .optional()?;
    let mut trend = Vec::new();
    let mut st = c.prepare(
        "SELECT substr(ts,1,10) d, sum(command='search'), sum(command='read'), sum(command='context'), sum(command='search' AND status='ok' AND result_count=0)
         FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY d ORDER BY d",
    )?;
    for r in st.query_map(wp(w), |r| {
        Ok(json!({"date": r.get::<_, String>(0)?, "search": r.get::<_, i64>(1)?, "read": r.get::<_, i64>(2)?, "context": r.get::<_, i64>(3)?, "zero_result_search": r.get::<_, i64>(4)?}))
    })? {
        trend.push(r?);
    }
    let missing = count(c, "SELECT count(*) FROM sources WHERE coverage_state='source_missing'", &[])?;
    let unknown = vec![json!({"field": "company_quota", "reason": "not observable locally"}), json!({"field": "answer_accuracy", "reason": "search presence is not accuracy; see evaluations"})];
    Ok(json!({
        "project": project_summary(p),
        "window": w.json(),
        "last_sync": last_sync,
        "coverage": {
            "known_sources": count(c, "SELECT count(*) FROM sources", &[])?,
            "missing_sources": missing,
            "unresolved_gaps": group(c, "SELECT kind, count(*) FROM source_gaps WHERE resolved=0 GROUP BY kind ORDER BY kind", &[])?,
            "pending_index": count(c, "SELECT count(*) FROM index_pending WHERE state='pending'", &[])?,
        },
        "totals": {
            "sessions": count(c, "SELECT count(*) FROM sessions", &[])?,
            "events": count(c, "SELECT count(*) FROM events", &[])?,
            "events_in_window": count(c, "SELECT count(*) FROM events WHERE ts >= ?1 AND ts < ?2", &wp(w))?,
            "retrieval_ops_in_window": count(c, "SELECT count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2", &wp(w))?,
        },
        "retrieval_trend": trend,
        "unknown": unknown,
    }))
}

pub fn retrieval(c: &Connection, p: &Project, w: &Window, offset: usize, limit: usize) -> Result<Value> {
    let searches_ok = count(c, "SELECT count(*) FROM retrieval_ops WHERE command='search' AND status='ok' AND ts >= ?1 AND ts < ?2", &wp(w))?;
    let zero = count(c, "SELECT count(*) FROM retrieval_ops WHERE command='search' AND status='ok' AND result_count=0 AND ts >= ?1 AND ts < ?2", &wp(w))?;
    let mut lat: Vec<f64> =
        c.prepare("SELECT elapsed_ms FROM retrieval_ops WHERE elapsed_ms IS NOT NULL AND ts >= ?1 AND ts < ?2")?.query_map(wp(w), |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    // Hops only for traces with explicit correlation (agent-supplied trace token or flag).
    let mut hops = serde_json::Map::new();
    let mut correlated_traces = 0i64;
    for r in c
        .prepare(
            "SELECT n, count(*) FROM (SELECT trace_id, count(*) n FROM retrieval_ops
               WHERE correlation IN ('explicit_trace_token','explicit_flag') AND ts >= ?1 AND ts < ?2 GROUP BY trace_id) GROUP BY n ORDER BY n",
        )?
        .query_map(wp(w), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
    {
        let (n, k) = r?;
        correlated_traces += k;
        hops.insert(n.to_string(), json!(k));
    }
    let mut repeated = Vec::new();
    for r in c
        .prepare(
            "SELECT substr(query_hash,1,12), count(*) n, max(query_text) FROM retrieval_ops WHERE query_hash IS NOT NULL AND ts >= ?1 AND ts < ?2
             GROUP BY query_hash HAVING n > 1 ORDER BY n DESC, 1 LIMIT 20",
        )?
        .query_map(wp(w), |r| Ok(json!({"query_hash_prefix": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)?, "query_text": r.get::<_, Option<String>>(2)?})))?
    {
        repeated.push(r?);
    }
    let limit = limit.clamp(1, MAX_PAGE);
    let ops = crate::analytics::search_history_conn(c, p, w, limit, offset, None)?;
    let n = ops["ops"].as_array().map(|a| a.len()).unwrap_or(0);
    Ok(json!({
        "window": w.json(),
        "counts_by_command": group(c, "SELECT command, count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY command ORDER BY command", &wp(w))?,
        "counts_by_actor": group(c, "SELECT actor, count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY actor ORDER BY actor", &wp(w))?,
        "zero_result": {"searches": searches_ok, "zero_result": zero, "rate": if searches_ok > 0 { json!(zero as f64 / searches_ok as f64) } else { Value::Null }, "note": "zero-result rate is not an accuracy metric"},
        "result_count": dist(c, "SELECT result_count FROM retrieval_ops WHERE command='search' AND status='ok' AND ts >= ?1 AND ts < ?2", &wp(w))?,
        "returned_tokens_estimated": dist(c, "SELECT estimated_tokens FROM retrieval_ops WHERE status='ok' AND ts >= ?1 AND ts < ?2", &wp(w))?,
        "returned_bytes": dist(c, "SELECT returned_bytes FROM retrieval_ops WHERE status='ok' AND ts >= ?1 AND ts < ?2", &wp(w))?,
        "latency_ms": {"n": lat.len(), "p50": util::percentile(&lat, 50.0), "p95": util::percentile(&lat, 95.0), "p99": util::percentile(&lat, 99.0)},
        "strategies": group(c, "SELECT strategy, count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY strategy ORDER BY strategy", &wp(w))?,
        "index_generations": group(c, "SELECT index_generation, count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY index_generation ORDER BY index_generation", &wp(w))?,
        "correlation": group(c, "SELECT correlation, count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY correlation ORDER BY correlation", &wp(w))?,
        "hops_correlated_traces": {"traces": correlated_traces, "distribution": hops, "definition": "operations per trace_id among explicitly correlated traces; traces may be censored at window edges"},
        "repeated_queries": repeated,
        "ops": ops["ops"],
        "next_cursor": next_cursor(offset, limit, n),
    }))
}

pub fn trace(c: &Connection, trace_id: &str) -> Result<Option<Value>> {
    let mut ops = Vec::new();
    let mut st = c.prepare(
        "SELECT op_id, ts, command, actor, correlation, strategy, result_count, estimated_tokens, truncated, status, outcome, query_text FROM retrieval_ops WHERE trace_id=?1 ORDER BY ts, op_id LIMIT 200",
    )?;
    let rows: Vec<(String, Value)> = st
        .query_map([trace_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                json!({"op_id": r.get::<_, String>(0)?, "ts": r.get::<_, String>(1)?, "command": r.get::<_, String>(2)?, "actor": r.get::<_, String>(3)?, "correlation": r.get::<_, String>(4)?,
                       "strategy": r.get::<_, Option<String>>(5)?, "result_count": r.get::<_, i64>(6)?, "estimated_tokens": r.get::<_, i64>(7)?, "truncated": r.get::<_, i64>(8)? != 0,
                       "status": r.get::<_, String>(9)?, "outcome": r.get::<_, String>(10)?, "query_text": r.get::<_, Option<String>>(11)?}),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(None);
    }
    for (op_id, mut v) in rows {
        let hits: Vec<Value> = c
            .prepare("SELECT rank, event_id, item_id, hit_kind, score_method FROM retrieval_hits WHERE op_id=?1 ORDER BY rank LIMIT 50")?
            .query_map([&op_id], |r| Ok(json!({"rank": r.get::<_, i64>(0)?, "event_id": r.get::<_, Option<String>>(1)?, "item_id": r.get::<_, Option<String>>(2)?, "hit_kind": r.get::<_, String>(3)?, "score_method": r.get::<_, Option<String>>(4)?})))?
            .collect::<rusqlite::Result<_>>()?;
        v["returned_hits"] = json!(hits);
        ops.push(v);
    }
    let feedback: Vec<Value> = c
        .prepare("SELECT rating, reason_category, ts FROM feedback WHERE trace_id=?1 ORDER BY ts")?
        .query_map([trace_id], |r| Ok(json!({"rating": r.get::<_, String>(0)?, "reason_category": r.get::<_, Option<String>>(1)?, "ts": r.get::<_, String>(2)?})))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(json!({"trace_id": trace_id, "ops": ops, "feedback": feedback, "note": "returned hits are not the same as events read or evidence confirmed"})))
}

/// Memory explorer. `layer`: L0 (memory items), working_sets, L1 (events), L2 (raw record metadata).
pub fn memory(c: &Connection, p: &Project, layer: &str, query: Option<&str>, offset: usize, limit: usize) -> Result<Value> {
    let limit = limit.clamp(1, MAX_PAGE);
    let active: String = c.query_row("SELECT value FROM project_meta WHERE key='active_generation'", [], |r| r.get(0)).optional()?.unwrap_or_else(|| "gen-0".into());
    let like = query.map(|q| format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")));
    let rows: Vec<Value> = match layer {
        "L0" => c
            .prepare(
                "SELECT m.item_id, m.generation_id, m.kind, m.topic, m.statement, m.status, m.confidence, m.origin, m.state, m.supersedes, m.conflicts, m.created_at, m.last_verified, m.expires_at,
                        (SELECT group_concat(l.event_id) FROM evidence_links l WHERE l.generation_id=m.generation_id AND l.derived_kind='item' AND l.derived_id=m.item_id),
                        (SELECT count(*) FROM evidence_links l WHERE l.generation_id=m.generation_id AND l.derived_kind='item' AND l.derived_id=m.item_id
                           AND NOT EXISTS (SELECT 1 FROM events e WHERE e.event_id=l.event_id))
                 FROM memory_items m WHERE m.generation_id IN (?1,'gen-manual') AND (?2 IS NULL OR m.statement LIKE ?2 ESCAPE '\\' OR m.topic LIKE ?2 ESCAPE '\\')
                 ORDER BY m.created_at DESC, m.item_id LIMIT ?3 OFFSET ?4",
            )?
            .query_map(params![active, like, limit as i64, offset as i64], |r| {
                Ok(json!({"item_id": r.get::<_, String>(0)?, "generation_id": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?, "topic": r.get::<_, Option<String>>(3)?,
                    "statement": r.get::<_, String>(4)?, "status": r.get::<_, String>(5)?, "confidence": r.get::<_, String>(6)?, "origin": r.get::<_, String>(7)?, "state": r.get::<_, String>(8)?,
                    "supersedes": serde_json::from_str::<Value>(&r.get::<_, String>(9)?).unwrap_or(Value::Null),
                    "conflicts": serde_json::from_str::<Value>(&r.get::<_, String>(10)?).unwrap_or(Value::Null),
                    "created_at": r.get::<_, String>(11)?, "last_verified": r.get::<_, Option<String>>(12)?, "expires_at": r.get::<_, Option<String>>(13)?,
                    "evidence_ids": r.get::<_, Option<String>>(14)?.map(|s| s.split(',').map(str::to_string).collect::<Vec<_>>()).unwrap_or_default(),
                    "missing_evidence_refs": r.get::<_, i64>(15)?}))
            })?
            .collect::<rusqlite::Result<_>>()?,
        "working_sets" => c
            .prepare("SELECT topic, version, estimated_tokens, item_ids, built_at, generation_id FROM working_sets WHERE generation_id=?1 AND (?2 IS NULL OR topic LIKE ?2 ESCAPE '\\') ORDER BY topic LIMIT ?3 OFFSET ?4")?
            .query_map(params![active, like, limit as i64, offset as i64], |r| {
                Ok(json!({"topic": r.get::<_, String>(0)?, "version": r.get::<_, i64>(1)?, "estimated_tokens": r.get::<_, i64>(2)?,
                    "item_ids": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(Value::Null), "built_at": r.get::<_, String>(4)?, "generation_id": r.get::<_, String>(5)?}))
            })?
            .collect::<rusqlite::Result<_>>()?,
        "L1" => c
            .prepare(
                "SELECT event_id, session_id, ts, role, kind, tool_name, substr(text,1,300), text_chars, flags, internal FROM events
                 WHERE (?1 IS NULL OR text LIKE ?1 ESCAPE '\\') ORDER BY ts DESC, id DESC LIMIT ?2 OFFSET ?3",
            )?
            .query_map(params![like, limit as i64, offset as i64], |r| {
                Ok(json!({"event_id": r.get::<_, String>(0)?, "session_id": r.get::<_, Option<String>>(1)?, "ts": r.get::<_, Option<String>>(2)?, "role": r.get::<_, Option<String>>(3)?,
                    "kind": r.get::<_, String>(4)?, "tool_name": r.get::<_, Option<String>>(5)?, "snippet": r.get::<_, String>(6)?, "text_chars": r.get::<_, i64>(7)?,
                    "flags": serde_json::from_str::<Value>(&r.get::<_, String>(8)?).unwrap_or(Value::Null), "internal": r.get::<_, i64>(9)? != 0}))
            })?
            .collect::<rusqlite::Result<_>>()?,
        "L2" => c
            .prepare(
                "SELECT record_id, source_id, generation, byte_start, byte_end, hash, parse_state, captured_at FROM raw_records
                 ORDER BY id DESC LIMIT ?1 OFFSET ?2",
            )?
            .query_map(params![limit as i64, offset as i64], |r| {
                Ok(json!({"record_id": r.get::<_, String>(0)?, "source_id": r.get::<_, String>(1)?, "generation": r.get::<_, i64>(2)?, "byte_start": r.get::<_, i64>(3)?,
                    "byte_end": r.get::<_, i64>(4)?, "hash": r.get::<_, String>(5)?, "parse_state": r.get::<_, String>(6)?, "captured_at": r.get::<_, String>(7)?}))
            })?
            .collect::<rusqlite::Result<_>>()?,
        _ => crate::bail_code!(crate::error::Code::Usage, "layer must be L0|working_sets|L1|L2"),
    };
    let n = rows.len();
    Ok(json!({
        "layer": layer,
        "active_generation": active,
        "raw_content_included": false,
        "raw_policy": if p.policy.allow_raw_read { "allowed_via_cli_read_raw" } else { "denied" },
        "rows": rows,
        "next_cursor": next_cursor(offset, limit, n),
    }))
}

pub fn health(ctx: &Ctx, c: &Connection, p: &Project, w: &Window) -> Result<Value> {
    let recent: Vec<Value> = c
        .prepare(
            "SELECT trigger, started_at, records_captured, malformed, partial_tails, missing_sources, errors, error_class, freshness, wall_ms, user_cpu_ms, sys_cpu_ms, peak_rss_bytes, lock_wait_ms
             FROM sync_runs ORDER BY started_at DESC LIMIT 20",
        )?
        .query_map([], |r| {
            Ok(json!({"trigger": r.get::<_, String>(0)?, "started_at": r.get::<_, String>(1)?, "records_captured": r.get::<_, i64>(2)?, "malformed": r.get::<_, i64>(3)?,
                "partial_tails": r.get::<_, i64>(4)?, "missing_sources": r.get::<_, i64>(5)?, "errors": r.get::<_, i64>(6)?, "error_class": r.get::<_, Option<String>>(7)?,
                "freshness": r.get::<_, String>(8)?, "wall_ms": r.get::<_, Option<f64>>(9)?, "user_cpu_ms": r.get::<_, Option<f64>>(10)?, "sys_cpu_ms": r.get::<_, Option<f64>>(11)?,
                "peak_rss_bytes": r.get::<_, Option<i64>>(12)?, "lock_wait_ms": r.get::<_, Option<f64>>(13)?}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let quick: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    let hooks_state = hooks::load_state(ctx).ok();
    let jobs = group(c, "SELECT state, count(*) FROM jobs GROUP BY state ORDER BY state", &[])?;
    let size = |n: &str| std::fs::metadata(p.store.join(n)).ok().map(|m| m.len());
    Ok(json!({
        "window": w.json(),
        "integrity": {"quick_check": quick, "full_verify": "run `ccmem verify` from the CLI"},
        "coverage_gaps": group(c, "SELECT kind, count(*) FROM source_gaps WHERE resolved=0 GROUP BY kind ORDER BY kind", &[])?,
        "sources_by_state": group(c, "SELECT coverage_state, count(*) FROM sources GROUP BY coverage_state ORDER BY coverage_state", &[])?,
        "pending_index": count(c, "SELECT count(*) FROM index_pending WHERE state='pending'", &[])?,
        "recent_sync_runs": recent,
        "sync_wall_ms": dist(c, "SELECT wall_ms FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2", &wp(w))?,
        "sync_peak_rss_bytes": dist(c, "SELECT peak_rss_bytes FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2", &wp(w))?,
        "scheduler_runs": count(c, "SELECT count(*) FROM sync_runs WHERE trigger='scheduler' AND started_at >= ?1 AND started_at < ?2", &wp(w))?,
        "job_backlog": jobs,
        "storage": {"db_bytes": size("memory.sqlite3"), "wal_bytes": size("memory.sqlite3-wal")},
        "integrations": {
            "hooks_installed": hooks_state.as_ref().map(|s| !s.hooks.is_empty()),
            "scheduler_installed": hooks_state.as_ref().map(|s| s.scheduler.is_some()),
            "note": "state recorded by ccmem; live launchctl/Claude checks via `ccmem doctor`",
        },
        "resource_note": "per-invocation getrusage of ccmem only; not Claude Code resource usage",
    }))
}

pub fn evaluations(c: &Connection, offset: usize, limit: usize) -> Result<Value> {
    let limit = limit.clamp(1, MAX_PAGE);
    let runs: Vec<Value> = c
        .prepare("SELECT run_id, kind, created_at, dataset_id, dataset_digest, snapshot_id, strategy, mode, k, metrics, status FROM eval_runs ORDER BY created_at DESC, run_id LIMIT ?1 OFFSET ?2")?
        .query_map(params![limit as i64, offset as i64], |r| {
            Ok(json!({"run_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "created_at": r.get::<_, String>(2)?, "dataset_id": r.get::<_, Option<String>>(3)?,
                "dataset_digest": r.get::<_, Option<String>>(4)?, "snapshot_id": r.get::<_, Option<String>>(5)?, "strategy": r.get::<_, Option<String>>(6)?, "mode": r.get::<_, Option<String>>(7)?,
                "k": r.get::<_, Option<i64>>(8)?, "metrics": serde_json::from_str::<Value>(&r.get::<_, String>(9)?).unwrap_or(Value::Null), "status": r.get::<_, String>(10)?}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let candidates: Vec<Value> = c
        .prepare("SELECT candidate_id, kind, created_at, signal, hypothesis, metric_target, risk, eval_refs, status, decision_at, rollback_pointer FROM candidates ORDER BY created_at DESC LIMIT 100")?
        .query_map([], |r| {
            Ok(json!({"candidate_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "created_at": r.get::<_, String>(2)?, "signal": r.get::<_, Option<String>>(3)?,
                "hypothesis": r.get::<_, String>(4)?, "metric_target": r.get::<_, Option<String>>(5)?, "risk": r.get::<_, Option<String>>(6)?,
                "eval_refs": serde_json::from_str::<Value>(&r.get::<_, String>(7)?).unwrap_or(Value::Null), "status": r.get::<_, String>(8)?,
                "decision_at": r.get::<_, Option<String>>(9)?, "rollback_available": r.get::<_, Option<String>>(10)?.is_some()}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let changes: Vec<Value> = c
        .prepare("SELECT ts, kind, target, actor FROM change_log ORDER BY ts DESC LIMIT 50")?
        .query_map([], |r| Ok(json!({"ts": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "target": r.get::<_, String>(2)?, "actor": r.get::<_, String>(3)?})))?
        .collect::<rusqlite::Result<_>>()?;
    let n = runs.len();
    Ok(json!({
        "runs": runs,
        "candidates": candidates,
        "feedback_by_rating": group(c, "SELECT rating, count(*) FROM feedback GROUP BY rating ORDER BY rating", &[])?,
        "recent_changes": changes,
        "generations": group(c, "SELECT status, count(*) FROM derived_generations GROUP BY status ORDER BY status", &[])?,
        "note": "offline retrieval replay (no model) and model task evaluation are separate run kinds",
        "next_cursor": next_cursor(offset, limit, n),
    }))
}

pub fn experiment(c: &Connection, run_id: &str) -> Result<Option<Value>> {
    let Some(mut run) = c
        .query_row("SELECT run_id, kind, created_at, metrics, manifest, status FROM eval_runs WHERE run_id=?1", [run_id], |r| {
            Ok(json!({"run_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "created_at": r.get::<_, String>(2)?,
                "metrics": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(Value::Null),
                "manifest": serde_json::from_str::<Value>(&r.get::<_, String>(4)?).unwrap_or(Value::Null), "status": r.get::<_, String>(5)?}))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let cases: Vec<Value> = c
        .prepare("SELECT case_id, split, task_type, result FROM eval_cases WHERE run_id=?1 ORDER BY case_id LIMIT 500")?
        .query_map([run_id], |r| {
            Ok(json!({"case_id": r.get::<_, String>(0)?, "split": r.get::<_, Option<String>>(1)?, "task_type": r.get::<_, Option<String>>(2)?,
                "result": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(Value::Null)}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    run["cases"] = json!(cases);
    Ok(Some(run))
}

pub fn exports(ctx: &Ctx, c: &Connection, p: &Project) -> Result<Value> {
    let log: Vec<Value> = c
        .prepare("SELECT export_id, ts, profile, period_start, period_end, files FROM exports_log ORDER BY ts DESC LIMIT 50")?
        .query_map([], |r| {
            Ok(json!({"export_id": r.get::<_, String>(0)?, "ts": r.get::<_, String>(1)?, "profile": r.get::<_, String>(2)?,
                "period_start": r.get::<_, Option<String>>(3)?, "period_end": r.get::<_, Option<String>>(4)?, "files": r.get::<_, i64>(5)?}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let qt_allowed = ctx.config.export.allow_query_text && p.policy.allow_query_text_export;
    Ok(json!({
        "profiles": [
            {"profile": "improvement", "privacy": "safe_metadata", "command": "ccmem export --profile improvement --days 30 --out ./reports/ccmem-improvement"},
            {"profile": "retrieval", "privacy": "safe_metadata", "command": "ccmem export --profile retrieval --format jsonl --out ./reports/retrieval.jsonl"},
            {"profile": "replay", "privacy": "query_text", "available": qt_allowed, "command": "ccmem export --profile replay --include-query-text --dry-run --out ./reports/replay"},
        ],
        "policy": {
            "query_text_captured": ctx.config.telemetry.capture_query_text,
            "query_text_export_allowed": qt_allowed,
            "raw_export_allowed": false,
            "note": "even metadata may be confidential; inspect before any transfer",
        },
        "coverage": {
            "retrieval_ops": count(c, "SELECT count(*) FROM retrieval_ops", &[])?,
            "feedback": count(c, "SELECT count(*) FROM feedback", &[])?,
            "eval_runs": count(c, "SELECT count(*) FROM eval_runs", &[])?,
        },
        "history": log,
        "manifest_preview": {"schema_version": crate::export::BUNDLE_SCHEMA_VERSION, "privacy": {"profile": "safe_metadata", "raw_content_included": false, "query_text_included": false, "paths_included": false}},
    }))
}

/// Open the project DB read-only and start a read transaction (consistent snapshot).
pub fn snapshot(p: &Project) -> Result<ProjectDb> {
    let db = ProjectDb::open_read_only(p)?;
    db.conn.execute_batch("BEGIN DEFERRED")?;
    // Touch a table so the WAL read mark (snapshot) is taken now.
    let _: i64 = db.conn.query_row("SELECT count(*) FROM project_meta", [], |r| r.get(0))?;
    Ok(db)
}
