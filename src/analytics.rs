//! `stats`, `usage`, `search-history`: read-only aggregation over project telemetry.
//!
//! Rules (spec §6 telemetry): observed vs estimated vs unknown are reported separately;
//! unavailable values are `null`, never a fabricated 0; percentiles carry their sample count;
//! retrieval output size is an estimate of text returned to the agent, not model input/billing.
use crate::app::Ctx;
use crate::budget;
use crate::registry::Project;
use crate::store::ProjectDb;
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

/// Inclusive-from / exclusive-to UTC window as normalized timestamps.
pub struct Window {
    pub from: String,
    pub to: String,
}

impl Window {
    pub fn parse(since: Option<&str>, until: Option<&str>) -> Result<Window> {
        let norm = |s: &str| -> Result<String> { util::parse_time(s).map(util::ts).map_err(|e| crate::error::app_err(crate::error::Code::Usage, format!("invalid time {s:?}: {e}"))) };
        Ok(Window { from: since.map(norm).transpose()?.unwrap_or_else(|| "0000-01-01T00:00:00.000Z".into()), to: until.map(norm).transpose()?.unwrap_or_else(|| "9999-12-31T23:59:59.999Z".into()) })
    }
    pub fn json(&self) -> Value {
        json!({"from": self.from, "to": self.to, "timezone": "UTC"})
    }
}

pub fn dist(c: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> Result<Value> {
    let mut v: Vec<f64> = c.prepare(sql)?.query_map(p, |r| r.get::<_, Option<f64>>(0))?.filter_map(|x| x.ok().flatten()).collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok(json!({
        "n": v.len(),
        "p50": util::percentile(&v, 50.0),
        "p95": util::percentile(&v, 95.0),
        "max": v.last(),
    }))
}

pub fn count(c: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> Result<i64> {
    Ok(c.query_row(sql, p, |r| r.get(0))?)
}

pub fn group(c: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> Result<Value> {
    let mut m = serde_json::Map::new();
    for row in c.prepare(sql)?.query_map(p, |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)))? {
        let (k, n) = row?;
        m.insert(k.unwrap_or_else(|| "unknown".into()), json!(n));
    }
    Ok(Value::Object(m))
}

fn file_size(p: &std::path::Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.len())
}

pub fn stats(_ctx: &Ctx, project: &Project, w: &Window) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    stats_conn(&db.conn, project, w)
}

pub fn stats_conn(c: &Connection, project: &Project, w: &Window) -> Result<Value> {
    let (f, t) = (&w.from, &w.to);
    let wp: [&dyn rusqlite::ToSql; 2] = [f, t];
    let db_path = project.store.join("memory.sqlite3");
    let wal = project.store.join("memory.sqlite3-wal");
    let last_sync: Option<Value> = c
        .query_row(
            "SELECT trigger, ended_at, freshness, records_captured, wall_ms FROM sync_runs ORDER BY started_at DESC LIMIT 1",
            [],
            |r| Ok(json!({"trigger": r.get::<_, String>(0)?, "ended_at": r.get::<_, Option<String>>(1)?, "freshness": r.get::<_, String>(2)?, "records_captured": r.get::<_, i64>(3)?, "wall_ms": r.get::<_, Option<f64>>(4)?})),
        )
        .optional()?;
    Ok(json!({
        "project_alias": project.alias,
        "window": w.json(),
        "capture": {
            "sources": count(c, "SELECT count(*) FROM sources", &[])?,
            "sessions": count(c, "SELECT count(*) FROM sessions", &[])?,
            "raw_records": count(c, "SELECT count(*) FROM raw_records", &[])?,
            "raw_bytes": count(c, "SELECT coalesce(sum(length(raw_bytes)),0) FROM raw_records", &[])?,
            "events_in_window": count(c, "SELECT count(*) FROM events WHERE ts >= ?1 AND ts < ?2", &wp)?,
            "events_without_timestamp": count(c, "SELECT count(*) FROM events WHERE ts IS NULL", &[])?,
            "events_by_kind": group(c, "SELECT kind, count(*) FROM events WHERE ts >= ?1 AND ts < ?2 GROUP BY kind ORDER BY kind", &wp)?,
            "internal_events": count(c, "SELECT count(*) FROM events WHERE internal=1", &[])?,
            "unresolved_gaps_by_kind": group(c, "SELECT kind, count(*) FROM source_gaps WHERE resolved=0 GROUP BY kind ORDER BY kind", &[])?,
        },
        "sync": {
            "runs_in_window": count(c, "SELECT count(*) FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2", &wp)?,
            "runs_by_trigger": group(c, "SELECT trigger, count(*) FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2 GROUP BY trigger ORDER BY trigger", &wp)?,
            "runs_by_freshness": group(c, "SELECT freshness, count(*) FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2 GROUP BY freshness ORDER BY freshness", &wp)?,
            "wall_ms": dist(c, "SELECT wall_ms FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2", &wp)?,
            "user_cpu_ms": dist(c, "SELECT user_cpu_ms FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2", &wp)?,
            "peak_rss_bytes": dist(c, "SELECT peak_rss_bytes FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2", &wp)?,
            "lock_wait_ms": dist(c, "SELECT lock_wait_ms FROM sync_runs WHERE started_at >= ?1 AND started_at < ?2", &wp)?,
            "last": last_sync,
            "measurement_note": "getrusage of the ccmem process only (macOS ru_maxrss bytes, normalized); not Claude Code's resource usage",
        },
        "retrieval": {
            "ops_by_command": group(c, "SELECT command, count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY command ORDER BY command", &wp)?,
            "ops_by_actor": group(c, "SELECT actor, count(*) FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2 GROUP BY actor ORDER BY actor", &wp)?,
            "zero_result_searches": count(c, "SELECT count(*) FROM retrieval_ops WHERE command='search' AND status='ok' AND result_count=0 AND ts >= ?1 AND ts < ?2", &wp)?,
            "errors": count(c, "SELECT count(*) FROM retrieval_ops WHERE status!='ok' AND ts >= ?1 AND ts < ?2", &wp)?,
            "elapsed_ms": dist(c, "SELECT elapsed_ms FROM retrieval_ops WHERE ts >= ?1 AND ts < ?2", &wp)?,
            "feedback_by_rating": group(c, "SELECT rating, count(*) FROM feedback WHERE ts >= ?1 AND ts < ?2 GROUP BY rating ORDER BY rating", &wp)?,
            "injections": count(c, "SELECT count(*) FROM injections WHERE ts >= ?1 AND ts < ?2", &wp)?,
        },
        "storage": {
            "db_bytes": file_size(&db_path),
            "wal_bytes": file_size(&wal),
        },
    }))
}

pub fn usage(ctx: &Ctx, project: &Project, w: &Window) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    usage_conn(ctx, &db.conn, project, w)
}

pub fn usage_conn(ctx: &Ctx, c: &Connection, project: &Project, w: &Window) -> Result<Value> {
    let wp: [&dyn rusqlite::ToSql; 2] = [&w.from, &w.to];
    // Observed interactive usage from transcripts, per model. Each field summed only where present;
    // `missing_*` counts observations that lacked that field (reported, not zero-filled).
    let mut per_model = Vec::new();
    let mut st = c.prepare(
        "SELECT coalesce(model,'unknown'), count(*),
                sum(input_tokens), sum(input_tokens IS NULL),
                sum(output_tokens), sum(output_tokens IS NULL),
                sum(cache_read_tokens), sum(cache_read_tokens IS NULL),
                sum(cache_write_tokens), sum(cache_write_tokens IS NULL),
                group_concat(DISTINCT raw_schema), group_concat(DISTINCT dedup_confidence)
         FROM usage_observations WHERE source='transcript' AND ts >= ?1 AND ts < ?2
         GROUP BY 1 ORDER BY 1",
    )?;
    for r in st.query_map(wp, |r| {
        let field = |i: usize| -> rusqlite::Result<Value> {
            let sum: Option<i64> = r.get(i)?;
            let missing: i64 = r.get(i + 1)?;
            let n: i64 = r.get(1)?;
            Ok(json!({"observed_sum": if missing == n { None } else { sum }, "missing_observations": missing}))
        };
        Ok(json!({
            "model": r.get::<_, String>(0)?,
            "observations": r.get::<_, i64>(1)?,
            "input_tokens": field(2)?,
            "output_tokens": field(4)?,
            "cache_read_tokens": field(6)?,
            "cache_write_tokens": field(8)?,
            "raw_schema": r.get::<_, Option<String>>(10)?,
            "dedup_confidence": r.get::<_, Option<String>>(11)?,
        }))
    })? {
        per_model.push(r?);
    }
    let assistant_events = count(c, "SELECT count(*) FROM events WHERE role='assistant' AND ts >= ?1 AND ts < ?2", &wp)?;
    let with_usage = count(c, "SELECT count(DISTINCT e.event_id) FROM events e JOIN usage_observations u ON u.event_id=e.event_id WHERE e.role='assistant' AND e.ts >= ?1 AND e.ts < ?2", &wp)?;
    let deduped_keys = count(c, "SELECT count(*) FROM usage_observations WHERE source='transcript' AND dedup_confidence='message_id_request_id' AND ts >= ?1 AND ts < ?2", &wp)?;
    let record_level = count(c, "SELECT count(*) FROM usage_observations WHERE source='transcript' AND dedup_confidence!='message_id_request_id' AND ts >= ?1 AND ts < ?2", &wp)?;
    // Retrieval output returned to the agent (estimate; not model input, not billing).
    let retrieval = c.query_row("SELECT count(*), coalesce(sum(returned_bytes),0), coalesce(sum(estimated_tokens),0) FROM retrieval_ops WHERE status='ok' AND ts >= ?1 AND ts < ?2", wp, |r| {
        Ok(json!({"ops": r.get::<_, i64>(0)?, "returned_bytes": r.get::<_, i64>(1)?, "estimated_tokens": r.get::<_, i64>(2)?}))
    })?;
    let injections = c.query_row("SELECT count(*), coalesce(sum(bytes),0), coalesce(sum(estimated_tokens),0) FROM injections WHERE ts >= ?1 AND ts < ?2", wp, |r| {
        Ok(json!({"count": r.get::<_, i64>(0)?, "bytes": r.get::<_, i64>(1)?, "estimated_tokens": r.get::<_, i64>(2)?}))
    })?;
    let background = background_jobs(ctx, project, w)?;
    Ok(json!({
        "project_alias": project.alias,
        "window": w.json(),
        "interactive_observed": {
            "per_model": per_model,
            "field_semantics": "anthropic-message-usage-v1: input_tokens excludes cache_read/cache_write; fields are not summed across categories",
            "dedup": {
                "message_id_request_id": deduped_keys,
                "record_level_unverified": record_level,
                "note": "streamed records sharing message id + request id are counted once; record-level keys may double count",
            },
            "coverage": {
                "assistant_events": assistant_events,
                "assistant_events_with_usage": with_usage,
                "assistant_events_without_own_usage_row": assistant_events - with_usage,
                "note": "events without their own row are streamed duplicates folded into one observation or records that carried no usage; their usage is unknown, not zero",
            },
        },
        "estimated": {
            "method": util::ESTIMATION_METHOD,
            "retrieval_output": retrieval,
            "session_start_injections": injections,
            "note": "estimates of text ccmem returned; actual model input/billing is not observed here",
        },
        "background_jobs": background,
        "company_quota": "not observed; ccmem does not infer organization quota or remaining balance",
    }))
}

fn background_jobs(ctx: &Ctx, project: &Project, w: &Window) -> Result<Value> {
    let Some(b) = budget::open(ctx, false)? else {
        return Ok(json!({"ledger": "absent", "jobs": 0, "automation_enabled": ctx.config.budget.automation_enabled}));
    };
    let mut by_state = serde_json::Map::new();
    let mut st = b.prepare(
        "SELECT state, count(*), sum(reserved_input), sum(reserved_output), sum(actual_input), sum(actual_output), sum(actual_cache_read), sum(actual_cache_write)
         FROM reservations WHERE project_id=?1 AND created_at >= ?2 AND created_at < ?3 GROUP BY state ORDER BY state",
    )?;
    for r in st.query_map(params![project.project_id, w.from, w.to], |r| {
        Ok((
            r.get::<_, String>(0)?,
            json!({
                "jobs": r.get::<_, i64>(1)?,
                "reserved": {"input": r.get::<_, Option<i64>>(2)?, "output": r.get::<_, Option<i64>>(3)?},
                "observed": {"input": r.get::<_, Option<i64>>(4)?, "output": r.get::<_, Option<i64>>(5)?, "cache_read": r.get::<_, Option<i64>>(6)?, "cache_write": r.get::<_, Option<i64>>(7)?},
            }),
        ))
    })? {
        let (k, v) = r?;
        by_state.insert(k, v);
    }
    Ok(json!({
        "ledger": "present",
        "automation_enabled": ctx.config.budget.automation_enabled,
        "by_state": by_state,
        "note": "uncertain reservations count at full reserved amount against the allowance",
        "allowances": budget::status(ctx)?.get("allowances").cloned().unwrap_or(Value::Null),
    }))
}

pub fn search_history(project: &Project, w: &Window, limit: usize, command: Option<&str>) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    search_history_conn(&db.conn, project, w, limit, 0, command)
}

pub fn search_history_conn(c: &Connection, project: &Project, w: &Window, limit: usize, offset: usize, command: Option<&str>) -> Result<Value> {
    let mut st = c.prepare(
        "SELECT o.op_id, o.trace_id, o.ts, o.command, o.actor, o.strategy, o.query_text, o.query_hash, o.topic,
                o.result_count, o.estimated_tokens, o.truncated, o.freshness, o.elapsed_ms, o.status, o.error_class,
                (SELECT group_concat(f.rating) FROM feedback f WHERE f.trace_id=o.trace_id)
         FROM retrieval_ops o
         WHERE o.ts >= ?1 AND o.ts < ?2 AND (?3 IS NULL OR o.command=?3)
         ORDER BY o.ts DESC, o.op_id DESC LIMIT ?4 OFFSET ?5",
    )?;
    let rows: Vec<Value> = st
        .query_map(params![w.from, w.to, command, limit as i64, offset as i64], |r| {
            Ok(json!({
                "op_id": r.get::<_, String>(0)?,
                "trace_id": r.get::<_, String>(1)?,
                "ts": r.get::<_, String>(2)?,
                "command": r.get::<_, String>(3)?,
                "actor": r.get::<_, String>(4)?,
                "strategy": r.get::<_, Option<String>>(5)?,
                "query_text": r.get::<_, Option<String>>(6)?,
                "query_hash": r.get::<_, Option<String>>(7)?,
                "topic": r.get::<_, Option<String>>(8)?,
                "result_count": r.get::<_, i64>(9)?,
                "estimated_tokens": r.get::<_, i64>(10)?,
                "truncated": r.get::<_, i64>(11)? != 0,
                "freshness": r.get::<_, Option<String>>(12)?,
                "elapsed_ms": r.get::<_, Option<f64>>(13)?,
                "status": r.get::<_, String>(14)?,
                "error_class": r.get::<_, Option<String>>(15)?,
                "feedback": r.get::<_, Option<String>>(16)?.map(|s| s.split(',').map(str::to_string).collect::<Vec<_>>()),
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({"project_alias": project.alias, "window": w.json(), "ops": rows}))
}
