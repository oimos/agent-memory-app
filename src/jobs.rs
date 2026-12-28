//! Persistent model-job queue (Phase 3): deterministic preprocessing in Rust, idempotent
//! enqueue, leases with crash recovery, budget reservation/settlement, bounded retries
//! (never for uncertain paid calls), and staged candidate output. No model is called
//! unless every approval/provider/budget gate passes; scheduled runs additionally require
//! `encoding.enabled` and `budget.automation_enabled`.

use crate::app::Ctx;
use crate::budget;
use crate::error::{Code, code_of};
use crate::memory;
use crate::provider::{self, ProviderError, Request};
use crate::registry::Project;
use crate::store::{ProjectDb, record_change};
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashSet;

pub const LEASE_SECS: i64 = 900;
const USEFUL_MIN_CHARS: usize = 20;

/// Bounded LLM input view for one encode range. Never stored; rebuilt from L1 at run time.
pub struct InputView {
    pub text: String,
    pub event_ids: Vec<String>,
    pub from_id: i64,
    pub to_id: i64,
    #[allow(dead_code)] // diagnostics
    pub events_considered: usize,
    pub useful: bool,
    pub truncated_outputs: usize,
    pub deduplicated_outputs: usize,
    pub digest: String,
}

type EvRow = (i64, String, Option<String>, String, String, String);

fn session_events(conn: &Connection, session: &str, after_id: i64, to_id: Option<i64>) -> Result<Vec<EvRow>> {
    let mut st = conn.prepare(
        "SELECT id, event_id, ts, kind, text, content_hash FROM events WHERE session_id=?1 AND id>?2 AND (?3 IS NULL OR id<=?3) AND internal=0 AND kind IN ('user_prompt','assistant_text','tool_result','summary') ORDER BY id",
    )?;
    let v = st.query_map(params![session, after_id, to_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// Deterministic preprocessing: keep user/assistant text, truncate giant tool output with an
/// explicit marker, deduplicate identical repeated tool output (LLM view only), bound tokens.
pub fn build_view(ctx: &Ctx, rows: &[EvRow], budget_tokens: u64) -> InputView {
    let trunc = ctx.config.encoding.tool_output_truncate_chars.max(100);
    let mut text = String::new();
    let mut ids = Vec::new();
    let mut seen: std::collections::HashMap<&str, &str> = Default::default();
    let (mut tr, mut dd, mut useful) = (0, 0, false);
    let mut from = 0;
    let mut to = 0;
    for (id, eid, ts, kind, body, hash) in rows {
        let body = provider::mask_secrets(&util::sanitize_text(body));
        let line_body = if kind == "tool_result" {
            if let Some(first) = seen.get(hash.as_str()) {
                dd += 1;
                format!("[identical tool output; see {first}]")
            } else {
                seen.insert(hash, eid);
                let n = body.chars().count();
                if n > trunc {
                    tr += 1;
                    // keep head and tail: errors/results often appear at the end
                    let head: String = body.chars().take(trunc / 2).collect();
                    let tail: String = body.chars().skip(n - trunc / 2).collect();
                    format!("{head} …[truncated {} chars; full text in L2 via `ccmem read --event {eid}`]… {tail}", n - trunc)
                } else {
                    body.clone()
                }
            }
        } else {
            body.clone()
        };
        let line = format!("[{eid}] {kind} {}: {}\n", ts.as_deref().unwrap_or("-"), line_body.replace('\n', " ⏎ "));
        if util::estimate_tokens(&text) + util::estimate_tokens(&line) > budget_tokens {
            break;
        }
        if from == 0 {
            from = *id;
        }
        to = *id;
        if matches!(kind.as_str(), "user_prompt" | "assistant_text") && body.trim().chars().count() >= USEFUL_MIN_CHARS {
            useful = true;
        }
        text.push_str(&line);
        ids.push(eid.clone());
    }
    let digest = util::hash_hex(text.as_bytes());
    InputView { text, event_ids: ids.clone(), from_id: from, to_id: to, events_considered: ids.len(), useful, truncated_outputs: tr, deduplicated_outputs: dd, digest }
}

fn idem_key(project_id: &str, scope: &str, range: &str, digest: &str, prior: &str, job_type: &str, prompt: &str, model: &str) -> String {
    util::hash_hex(format!("{project_id}|{scope}|{range}|{digest}|{prior}|{job_type}|{prompt}|{}|{model}", provider::OUTPUT_SCHEMA_VERSION).as_bytes())
}

/// Target generation for new output: current staged candidate if any, else active.
fn base_generation(conn: &Connection) -> Result<String> {
    let active: String = conn.query_row("SELECT value FROM project_meta WHERE key='active_generation'", [], |r| r.get(0)).optional()?.unwrap_or_else(|| "gen-0".into());
    Ok(conn
        .query_row("SELECT generation_id FROM derived_generations WHERE status='staged' AND parent_id=?1 AND kind='model_candidate' ORDER BY created_at DESC LIMIT 1", [&active], |r| r.get(0))
        .optional()?
        .unwrap_or(active))
}

#[allow(clippy::too_many_arguments)]
fn insert_job(conn: &Connection, ctx: &Ctx, job_type: &str, key: &str, digest: &str, ranges: &Value, prior: &str, prompt: &str, est: u64) -> Result<(String, bool)> {
    if let Some((id, st)) = conn.query_row("SELECT job_id, state FROM jobs WHERE idempotency_key=?1", [key], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()? {
        let _ = st;
        return Ok((id, false));
    }
    let id = util::new_id("job");
    conn.execute(
        "INSERT INTO jobs(job_id, job_type, idempotency_key, state, input_digest, input_ranges, prior_generation, provider, model, prompt_version, schema_version, est_input_tokens, created_at, updated_at)
         VALUES (?1,?2,?3,'pending',?4,?5,?6,?7,?8,?9,?10,?11,?12,?12)",
        params![id, job_type, key, digest, ranges.to_string(), prior, ctx.config.provider.kind, ctx.config.encoding.model, prompt, provider::OUTPUT_SCHEMA_VERSION, est as i64, util::now_ts()],
    )?;
    Ok((id, true))
}

/// Enqueue encode jobs for sessions with enough new idle content. Never calls a provider.
pub fn enqueue_encode(ctx: &Ctx, project: &Project, manual: bool, only_session: Option<&str>) -> Result<Value> {
    let db = ProjectDb::open(project, 5000)?;
    let conn = &db.conn;
    let instr_tokens = util::estimate_tokens(provider::ENCODE_PROMPT);
    let budget_tokens = ctx.config.encoding.max_input_estimated_tokens.saturating_sub(instr_tokens).max(200);
    let idle_before = util::ts(util::now() - chrono::Duration::minutes(ctx.config.encoding.min_idle_minutes as i64));
    let interval_after = util::ts(util::now() - chrono::Duration::hours(ctx.config.encoding.min_interval_hours as i64));
    let sessions: Vec<String> = {
        let mut st = conn.prepare("SELECT DISTINCT session_id FROM events WHERE session_id IS NOT NULL AND internal=0 AND (?1 IS NULL OR session_id=?1) ORDER BY session_id")?;
        st.query_map([only_session], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let prior = base_generation(conn)?;
    let mut out = Vec::new();
    for s in sessions {
        let cursor: i64 = conn.query_row("SELECT last_seq FROM encode_cursor WHERE session_id=?1", [&s], |r| r.get(0)).optional()?.unwrap_or(0);
        // Do not enqueue while an earlier job for this session is unresolved.
        let open: Option<String> = conn
            .query_row(
                "SELECT job_id FROM jobs WHERE job_type='encode' AND json_extract(input_ranges,'$.session_id')=?1 AND state IN ('pending','leased','running','retryable','budget_blocked','uncertain','failed') LIMIT 1",
                [&s],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(j) = open {
            out.push(json!({"session_id": s, "skipped": "unresolved_job", "job_id": j}));
            continue;
        }
        let rows = session_events(conn, &s, cursor, None)?;
        if rows.len() < ctx.config.encoding.min_new_events.max(1) {
            out.push(json!({"session_id": s, "skipped": "below_min_new_events", "new_events": rows.len()}));
            continue;
        }
        let last_ts = rows.iter().filter_map(|r| r.2.clone()).max().unwrap_or_default();
        if !manual && last_ts.as_str() > idle_before.as_str() {
            out.push(json!({"session_id": s, "skipped": "not_idle"}));
            continue;
        }
        if !manual {
            let recent: i64 =
                conn.query_row("SELECT count(*) FROM jobs WHERE job_type='encode' AND json_extract(input_ranges,'$.session_id')=?1 AND created_at > ?2", params![s, interval_after], |r| r.get(0))?;
            if recent > 0 {
                out.push(json!({"session_id": s, "skipped": "min_interval"}));
                continue;
            }
        }
        let view = build_view(ctx, &rows, budget_tokens);
        if !view.useful || view.event_ids.is_empty() {
            // No useful content: no job, cursor advances (nothing worth paying for).
            conn.execute(
                "INSERT INTO encode_cursor(session_id, last_seq) VALUES (?1,?2) ON CONFLICT(session_id) DO UPDATE SET last_seq=excluded.last_seq",
                params![s, rows.last().map(|r| r.0).unwrap_or(cursor)],
            )?;
            out.push(json!({"session_id": s, "skipped": "no_useful_content"}));
            continue;
        }
        let range = format!("{}-{}", view.from_id, view.to_id);
        let key = idem_key(&project.project_id, &s, &range, &view.digest, &prior, "encode", provider::ENCODE_PROMPT_VERSION, &ctx.config.encoding.model);
        let ranges = json!({"session_id": s, "after_id": cursor, "from_id": view.from_id, "to_id": view.to_id, "events": view.event_ids.len(),
            "truncated_tool_outputs": view.truncated_outputs, "deduplicated_tool_outputs": view.deduplicated_outputs});
        let est = instr_tokens + util::estimate_tokens(&view.text);
        let (id, created) = insert_job(conn, ctx, "encode", &key, &view.digest, &ranges, &prior, provider::ENCODE_PROMPT_VERSION, est)?;
        out.push(json!({"session_id": s, "job_id": id, "created": created, "est_input_tokens": est, "events": view.event_ids.len()}));
    }
    Ok(json!({"enqueued": out.iter().filter(|v| v["created"] == true).count(), "sessions": out}))
}

/// Items written by encode jobs since the last successful consolidation (the delta).
fn consolidation_delta(conn: &Connection, gen_id: &str) -> Result<(Vec<(String, Option<String>, Option<String>, String)>, Vec<String>, i64)> {
    let last: String = conn.query_row("SELECT coalesce(max(updated_at),'') FROM jobs WHERE job_type='consolidate' AND state='succeeded'", [], |r| r.get(0))?;
    let jobs: Vec<String> = {
        let mut st = conn.prepare("SELECT job_id FROM jobs WHERE job_type='encode' AND state='succeeded' AND updated_at > ?1 AND json_extract(result,'$.no_op') IS NOT 1")?;
        st.query_map([&last], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut new_items = Vec::new();
    for j in &jobs {
        let mut st = conn.prepare("SELECT item_id, topic, effective_at, statement FROM memory_items WHERE generation_id=?1 AND state='active' AND origin LIKE ?2 AND status!='superseded'")?;
        for r in st.query_map(params![gen_id, format!("%:job:{j}")], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
            new_items.push(r?);
        }
    }
    Ok((new_items, jobs.clone(), jobs.len() as i64))
}

fn consolidation_view(conn: &Connection, gen_id: &str, new_items: &[(String, Option<String>, Option<String>, String)], budget_tokens: u64) -> Result<(String, Vec<String>, Vec<String>)> {
    let topics: HashSet<Option<String>> = new_items.iter().map(|i| i.1.clone()).collect();
    let new_ids: HashSet<&String> = new_items.iter().map(|i| &i.0).collect();
    let mut rows = new_items.to_vec();
    let mut context_ids = Vec::new();
    for t in &topics {
        let mut st =
            conn.prepare("SELECT item_id, topic, effective_at, statement FROM memory_items WHERE generation_id=?1 AND state='active' AND status!='superseded' AND topic IS ?2 ORDER BY item_id")?;
        for r in st.query_map(params![gen_id, t], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
            let r = r?;
            if !new_ids.contains(&r.0) {
                context_ids.push(r.0.clone());
                rows.push(r);
            }
        }
    }
    rows.sort_by(|a, b| a.2.cmp(&b.2).then(a.0.cmp(&b.0)));
    let mut text = String::new();
    let mut ids = Vec::new();
    for (id, _t, eff, stmt) in rows {
        let line = format!("[{id}] item {}: {}\n", eff.as_deref().unwrap_or("-"), util::sanitize_text(&stmt).replace('\n', " "));
        if util::estimate_tokens(&text) + util::estimate_tokens(&line) > budget_tokens {
            break;
        }
        text.push_str(&line);
        ids.push(id);
    }
    Ok((text, ids, context_ids))
}

pub fn enqueue_consolidate(ctx: &Ctx, project: &Project, manual: bool) -> Result<Value> {
    let db = ProjectDb::open(project, 5000)?;
    let conn = &db.conn;
    let gen_id = base_generation(conn)?;
    let (new_items, jobs, n) = consolidation_delta(conn, &gen_id)?;
    if !manual && n < ctx.config.consolidation.min_pending_summaries as i64 {
        return Ok(json!({"skipped": "below_min_pending_summaries", "eligible_encode_results": n}));
    }
    if new_items.is_empty() {
        return Ok(json!({"skipped": "no_new_items", "eligible_encode_results": n}));
    }
    let instr = util::estimate_tokens(provider::CONSOLIDATE_PROMPT);
    let budget_tokens = ctx.config.encoding.max_input_estimated_tokens.saturating_sub(instr).max(200);
    let (text, ids, context_ids) = consolidation_view(conn, &gen_id, &new_items, budget_tokens)?;
    let digest = util::hash_hex(text.as_bytes());
    let key = idem_key(&project.project_id, "consolidate", &jobs.join(","), &digest, &gen_id, "consolidate", provider::CONSOLIDATE_PROMPT_VERSION, &ctx.config.encoding.model);
    let new_ids: Vec<&String> = new_items.iter().map(|i| &i.0).collect();
    let ranges = json!({"generation_id": gen_id, "encode_jobs": jobs, "new_item_ids": new_ids, "context_item_ids": context_ids, "supplied_item_ids": ids});
    let est = instr + util::estimate_tokens(&text);
    let (id, created) = insert_job(conn, ctx, "consolidate", &key, &digest, &ranges, &gen_id, provider::CONSOLIDATE_PROMPT_VERSION, est)?;
    Ok(json!({"job_id": id, "created": created, "est_input_tokens": est, "new_items": new_ids.len(), "context_items": context_ids.len()}))
}

/// Recover expired leases: leased → pending (provider never invoked; reservation released),
/// running → uncertain (paid call may have happened; reservation kept as uncertain).
pub fn recover(ctx: &Ctx, conn: &Connection) -> Result<Value> {
    let now = util::now_ts();
    let expired: Vec<(String, String, i64)> = {
        let mut st = conn.prepare("SELECT job_id, state, attempts FROM jobs WHERE state IN ('leased','running') AND lease_expires < ?1")?;
        st.query_map([&now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let mut out = Vec::new();
    for (id, st, att) in expired {
        let rk = format!("{id}#{att}");
        if st == "leased" {
            budget::release(ctx, &rk, "lease expired before provider invocation")?;
            conn.execute("UPDATE jobs SET state='pending', lease_owner=NULL, lease_expires=NULL, updated_at=?2 WHERE job_id=?1", params![id, now])?;
            out.push(json!({"job_id": id, "from": "leased", "to": "pending"}));
        } else {
            budget::mark_uncertain(ctx, &rk, "worker lost while running; outcome unknown")?;
            conn.execute(
                "UPDATE jobs SET state='uncertain', lease_owner=NULL, lease_expires=NULL, last_error='worker lost while running (lease expired); not retried automatically', updated_at=?2 WHERE job_id=?1",
                params![id, now],
            )?;
            out.push(json!({"job_id": id, "from": "running", "to": "uncertain"}));
        }
    }
    Ok(json!(out))
}

pub struct RunOpts<'a> {
    pub scheduled: bool,
    pub max_jobs: usize,
    pub job_id: Option<&'a str>,
}

fn set_state(conn: &Connection, id: &str, state: &str, err: Option<&str>, result: Option<&Value>) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET state=?2, last_error=coalesce(?3, last_error), result=coalesce(?4, result), lease_owner=NULL, lease_expires=NULL, updated_at=?5 WHERE job_id=?1",
        params![id, state, err.map(|e| util::truncate_utf8(e, 400).to_string()), result.map(|r| r.to_string()), util::now_ts()],
    )?;
    Ok(())
}

/// Deterministic jittered exponential backoff (seconds) for safe retryable errors.
pub fn backoff_secs(job_id: &str, attempt: i64) -> i64 {
    let base = 60i64 * (1 << attempt.clamp(0, 6));
    let jitter = i64::from_str_radix(&util::short_hash(format!("{job_id}#{attempt}").as_bytes(), 4), 16).unwrap_or(0) % 30;
    base + jitter
}

pub fn run(ctx: &Ctx, project: &Project, o: &RunOpts) -> Result<Value> {
    if std::env::var_os(crate::hooks::INTERNAL_ENV).is_some() {
        crate::bail_code!(Code::PolicyBlocked, "refusing to run model jobs inside a CCMEM internal worker (recursion guard)");
    }
    if o.scheduled && !(ctx.config.encoding.enabled && ctx.config.budget.automation_enabled) {
        return Ok(json!({"ran": 0, "blocked": "scheduled model jobs require encoding.enabled and budget.automation_enabled"}));
    }
    let db = ProjectDb::open(project, 5000)?;
    let recovered = recover(ctx, &db.conn)?;
    let model = ctx.config.encoding.model.clone();
    if let Err(reason) = provider::gate(ctx, &model) {
        return Ok(json!({"ran": 0, "recovered": recovered, "blocked": reason, "note": "jobs remain pending; deterministic features are unaffected"}));
    }
    let Some(_llm) = crate::lock::try_lock(&ctx.root.join("llm-jobs.lock"), std::time::Duration::from_millis(0))? else {
        return Ok(json!({"ran": 0, "recovered": recovered, "skipped": "another model job runner holds the global lock (concurrency 1)"}));
    };
    let prov = provider::select(ctx, &model)?;
    let mut results = Vec::new();
    let mut stop = None;
    while results.len() < o.max_jobs.max(1) {
        let now = util::now_ts();
        let pick: Option<(String, String, String, i64, String, String, i64, String)> = db
            .conn
            .query_row(
                "SELECT job_id, job_type, state, attempts, input_digest, input_ranges, max_attempts, coalesce(model,'') FROM jobs
                 WHERE (?1 IS NULL OR job_id=?1) AND paused=0 AND state IN ('pending','retryable','budget_blocked') AND (next_eligible_at IS NULL OR next_eligible_at <= ?2)
                   AND (?3 = 0 OR job_type != 'consolidate' OR 1=?4)
                 ORDER BY created_at, job_id LIMIT 1",
                params![o.job_id, now, o.scheduled as i64, ctx.config.consolidation.enabled as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
            )
            .optional()?;
        let Some((id, jt, prev_state, attempts, digest, ranges, max_att, job_model)) = pick else { break };
        if job_model != model {
            set_state(&db.conn, &id, "policy_blocked", Some("job model differs from configured encoding.model (no fallback)"), None)?;
            results.push(json!({"job_id": id, "state": "policy_blocked"}));
            continue;
        }
        let attempt = attempts + 1;
        let owner = format!("pid-{}", std::process::id());
        let lease = util::ts(util::now() + chrono::Duration::seconds(LEASE_SECS));
        let n = db.conn.execute(
            "UPDATE jobs SET state='leased', lease_owner=?2, lease_expires=?3, attempts=?4, updated_at=?5 WHERE job_id=?1 AND state=?6",
            params![id, owner, lease, attempt, now, prev_state],
        )?;
        if n == 0 {
            continue;
        }
        util::failpoint("job_after_lease");
        let r = run_one(ctx, &db, prov.as_ref(), &id, &jt, attempt, max_att, &digest, &ranges, &model);
        match r {
            Ok((v, s)) => {
                results.push(v);
                if let Some(s) = s {
                    stop = Some(s);
                    break;
                }
            }
            Err(e) => {
                let _ = set_state(&db.conn, &id, "failed", Some(&format!("internal error ({:?})", code_of(&e))), None);
                results.push(json!({"job_id": id, "state": "failed", "error_code": code_of(&e).exit_code()}));
                stop = Some("internal error".to_string());
                break;
            }
        }
    }
    Ok(json!({"ran": results.len(), "provider": prov.name(), "recovered": recovered, "jobs": results, "stopped": stop}))
}

/// Run one leased job. Returns (result, Some(stop_reason) to stop the run).
#[allow(clippy::too_many_arguments)]
fn run_one(ctx: &Ctx, db: &ProjectDb, prov: &dyn provider::MemoryProvider, id: &str, jt: &str, attempt: i64, max_att: i64, digest: &str, ranges: &str, model: &str) -> Result<(Value, Option<String>)> {
    let conn = &db.conn;
    let ranges: Value = serde_json::from_str(ranges)?;
    // Rebuild the exact input view and verify it still matches (purge/rebuild safety).
    let (instruction, evidence, allowed_events, allowed_items, session) = if jt == "encode" {
        let s = ranges["session_id"].as_str().unwrap_or_default().to_string();
        let rows = session_events(conn, &s, ranges["after_id"].as_i64().unwrap_or(0), ranges["to_id"].as_i64())?;
        let budget_tokens = ctx.config.encoding.max_input_estimated_tokens.saturating_sub(util::estimate_tokens(provider::ENCODE_PROMPT)).max(200);
        let view = build_view(ctx, &rows, budget_tokens);
        if view.digest != digest {
            set_state(conn, id, "failed", Some("input changed since enqueue (purged or rebuilt); re-enqueue"), None)?;
            budget::release(ctx, &format!("{id}#{attempt}"), "not invoked")?;
            return Ok((json!({"job_id": id, "state": "failed", "reason": "input_changed"}), None));
        }
        let ev: HashSet<String> = view.event_ids.iter().cloned().collect();
        (provider::ENCODE_PROMPT, view.text, ev, HashSet::new(), Some(s))
    } else {
        let gen_id = ranges["generation_id"].as_str().unwrap_or_default().to_string();
        let new_items: Vec<(String, Option<String>, Option<String>, String)> = {
            let ids: Vec<String> = ranges["new_item_ids"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let mut v = Vec::new();
            for i in ids {
                if let Some(r) = conn
                    .query_row("SELECT item_id, topic, effective_at, statement FROM memory_items WHERE generation_id=?1 AND item_id=?2 AND state='active'", params![gen_id, i], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .optional()?
                {
                    v.push(r);
                }
            }
            v
        };
        let budget_tokens = ctx.config.encoding.max_input_estimated_tokens.saturating_sub(util::estimate_tokens(provider::CONSOLIDATE_PROMPT)).max(200);
        let (text, ids, _) = consolidation_view(conn, &gen_id, &new_items, budget_tokens)?;
        if util::hash_hex(text.as_bytes()) != digest {
            set_state(conn, id, "failed", Some("consolidation input changed since enqueue; re-enqueue"), None)?;
            return Ok((json!({"job_id": id, "state": "failed", "reason": "input_changed"}), None));
        }
        (provider::CONSOLIDATE_PROMPT, text, HashSet::new(), ids.into_iter().collect::<HashSet<_>>(), None)
    };
    let est = util::estimate_tokens(instruction) + util::estimate_tokens(&evidence);
    if est > ctx.config.encoding.max_input_estimated_tokens + 500 {
        set_state(conn, id, "failed", Some("oversized input"), None)?;
        return Ok((json!({"job_id": id, "state": "failed", "reason": "oversized_input"}), None));
    }
    let rkey = format!("{id}#{attempt}");
    let resv = match budget::reserve(ctx, &db.project.project_id, &rkey, model, est as i64, ctx.config.encoding.max_output_target_tokens as i64) {
        Ok(r) => r,
        Err(e) if code_of(&e) == Code::BudgetBlocked => {
            conn.execute(
                "UPDATE jobs SET state='budget_blocked', attempts=attempts-1, last_error=?2, lease_owner=NULL, lease_expires=NULL, updated_at=?3 WHERE job_id=?1",
                params![id, util::truncate_utf8(&e.to_string(), 300), util::now_ts()],
            )?;
            return Ok((json!({"job_id": id, "state": "budget_blocked", "reason": e.to_string()}), Some("budget blocked".into())));
        }
        Err(e) => {
            set_state(conn, id, "uncertain", Some(&format!("reservation conflict: {e}")), None)?;
            return Ok((json!({"job_id": id, "state": "uncertain"}), Some("reservation conflict".into())));
        }
    };
    conn.execute("UPDATE jobs SET state='running', reservation_id=?2, updated_at=?3 WHERE job_id=?1", params![id, resv.reservation_id, util::now_ts()])?;
    util::failpoint("job_after_reserve");
    let resp = prov.invoke(&Request { job_id: id, job_type: jt, model, instruction, evidence: &evidence, max_output_tokens: ctx.config.encoding.max_output_target_tokens });
    let resp = match resp {
        Ok(r) => r,
        Err(ProviderError::Retryable(m)) => {
            budget::release(ctx, &rkey, "provider reported safe retryable error before processing")?;
            if attempt < max_att {
                let next = util::ts(util::now() + chrono::Duration::seconds(backoff_secs(id, attempt)));
                conn.execute(
                    "UPDATE jobs SET state='retryable', next_eligible_at=?2, last_error=?3, lease_owner=NULL, lease_expires=NULL, updated_at=?4 WHERE job_id=?1",
                    params![id, next, m, util::now_ts()],
                )?;
                return Ok((json!({"job_id": id, "state": "retryable", "next_eligible_at": next}), None));
            }
            set_state(conn, id, "failed", Some(&format!("max attempts reached: {m}")), None)?;
            return Ok((json!({"job_id": id, "state": "failed", "reason": "max_attempts"}), None));
        }
        Err(e @ (ProviderError::Uncertain(_) | ProviderError::Fatal(_))) => {
            budget::mark_uncertain(ctx, &rkey, "provider outcome unknown")?;
            set_state(conn, id, "uncertain", Some(&format!("{e}; reservation kept; resolve explicitly with `ccmem jobs resolve`")), None)?;
            return Ok((json!({"job_id": id, "state": "uncertain"}), Some("uncertain provider outcome".into())));
        }
    };
    let usage_state = budget::settle(ctx, &rkey, resp.usage.as_ref(), "job completed")?;
    let mut stop = None;
    if let Some(u) = &resp.usage
        && (u.input.unwrap_or(0) > resv.reserved_input || u.output.unwrap_or(0) > resv.reserved_output)
    {
        stop = Some("observed usage exceeded reservation; stopping further jobs".to_string());
    }
    let usage_json = json!({"usage_state": usage_state, "observed": resp.usage, "reserved_input": resv.reserved_input, "reserved_output": resv.reserved_output, "resolved_model": resp.resolved_model});
    if let Err(m) = provider::model_matches(ctx, resp.resolved_model.as_deref()) {
        set_state(conn, id, "failed", Some(&m), Some(&json!({"usage": usage_json})))?;
        return Ok((json!({"job_id": id, "state": "failed", "reason": "model_mismatch"}), Some("model mismatch".into())));
    }
    let out = match provider::validate_output(&resp.text, &allowed_events, &allowed_items, 40) {
        Ok(o) => o,
        Err(e) => {
            set_state(conn, id, "failed", Some(&e.to_string()), Some(&json!({"usage": usage_json})))?;
            return Ok((json!({"job_id": id, "state": "failed", "reason": "invalid_output", "usage_state": usage_state}), stop));
        }
    };
    let tx = conn.unchecked_transaction()?;
    let result = if out.no_new_information {
        json!({"no_op": true, "input_digest": digest, "usage": usage_json})
    } else {
        let gen_id = memory::staged_candidate(&tx, &format!("job:{id}"))?;
        let w = memory::write_output(&tx, &gen_id, id, session.as_deref(), &out, model, ctx.config.storage.chunk_chars)?;
        tx.execute("UPDATE jobs SET target_generation=?2 WHERE job_id=?1", params![id, gen_id])?;
        json!({"no_op": false, "output": w, "usage": usage_json})
    };
    if jt == "encode"
        && let Some(s) = &session
    {
        tx.execute(
            "INSERT INTO encode_cursor(session_id, last_seq, last_job_id) VALUES (?1,?2,?3) ON CONFLICT(session_id) DO UPDATE SET last_seq=excluded.last_seq, last_job_id=excluded.last_job_id",
            params![s, ranges["to_id"].as_i64().unwrap_or(0), id],
        )?;
    }
    tx.execute("UPDATE jobs SET state='succeeded', result=?2, lease_owner=NULL, lease_expires=NULL, updated_at=?3 WHERE job_id=?1", params![id, result.to_string(), util::now_ts()])?;
    tx.commit()?;
    Ok((json!({"job_id": id, "state": "succeeded", "no_op": out.no_new_information, "usage_state": usage_state, "target_generation": result["output"]["generation_id"]}), stop))
}

pub fn status(ctx: &Ctx, project: &Project) -> Result<Value> {
    let db = ProjectDb::open(project, 5000)?;
    let recovered = recover(ctx, &db.conn)?;
    let mut st = db.conn.prepare("SELECT state, count(*) FROM jobs GROUP BY state ORDER BY state")?;
    let counts: serde_json::Map<String, Value> = st.query_map([], |r| Ok((r.get::<_, String>(0)?, json!(r.get::<_, i64>(1)?))))?.collect::<rusqlite::Result<_>>()?;
    let mut st = db.conn.prepare(
        "SELECT job_id, job_type, state, attempts, max_attempts, next_eligible_at, est_input_tokens, model, prompt_version, created_at, updated_at, last_error, target_generation, input_ranges, json_extract(result,'$.usage.usage_state'), json_extract(result,'$.no_op')
         FROM jobs ORDER BY created_at DESC, job_id LIMIT 50",
    )?;
    let jobs: Vec<Value> = st
        .query_map([], |r| {
            let ranges: Value = serde_json::from_str(&r.get::<_, String>(13)?).unwrap_or(Value::Null);
            Ok(json!({"job_id": r.get::<_, String>(0)?, "job_type": r.get::<_, String>(1)?, "state": r.get::<_, String>(2)?, "attempts": r.get::<_, i64>(3)?, "max_attempts": r.get::<_, i64>(4)?,
                "next_eligible_at": r.get::<_, Option<String>>(5)?, "est_input_tokens": r.get::<_, i64>(6)?, "model": r.get::<_, Option<String>>(7)?, "prompt_version": r.get::<_, String>(8)?,
                "created_at": r.get::<_, String>(9)?, "updated_at": r.get::<_, String>(10)?, "last_error": r.get::<_, Option<String>>(11)?, "target_generation": r.get::<_, Option<String>>(12)?,
                "session_id": ranges["session_id"], "events": ranges["events"], "usage_state": r.get::<_, Option<String>>(14)?, "no_op": r.get::<_, Option<i64>>(15)?.map(|x| x == 1)}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let gates = json!({
        "provider_kind": ctx.config.provider.kind,
        "provider_gate": provider::gate(ctx, &ctx.config.encoding.model).err().unwrap_or_else(|| "ok".into()),
        "encoding_enabled": ctx.config.encoding.enabled, "consolidation_enabled": ctx.config.consolidation.enabled,
        "automation_enabled": ctx.config.budget.automation_enabled,
    });
    Ok(json!({"counts": counts, "gates": gates, "recovered": recovered, "jobs": jobs}))
}

/// Explicit human resolution for uncertain/failed/blocked jobs.
pub fn resolve(project: &Project, job_id: &str, action: &str, reason: &str, actor: &str) -> Result<Value> {
    let db = ProjectDb::open(project, 5000)?;
    let state: String =
        db.conn.query_row("SELECT state FROM jobs WHERE job_id=?1", [job_id], |r| r.get(0)).optional()?.ok_or_else(|| crate::error::app_err(Code::NotFound, format!("job {job_id} not found")))?;
    let (allowed, to): (&[&str], &str) = match action {
        "retry" => (&["uncertain", "failed", "budget_blocked", "policy_blocked", "canceled"], "pending"),
        "fail" => (&["uncertain", "retryable", "budget_blocked", "policy_blocked"], "failed"),
        "cancel" => (&["pending", "retryable", "budget_blocked", "policy_blocked", "uncertain", "failed"], "canceled"),
        _ => crate::bail_code!(Code::Usage, "--action must be retry|fail|cancel"),
    };
    if !allowed.contains(&state.as_str()) {
        crate::bail_code!(Code::Conflict, "cannot {action} a job in state {state}");
    }
    if reason.trim().is_empty() {
        crate::bail_code!(Code::Usage, "--reason is required");
    }
    db.conn.execute(
        "UPDATE jobs SET state=?2, next_eligible_at=NULL, max_attempts=CASE WHEN ?2='pending' THEN attempts+3 ELSE max_attempts END, updated_at=?3 WHERE job_id=?1",
        params![job_id, to, util::now_ts()],
    )?;
    record_change(&db.conn, "job_resolve", job_id, Some(&state), Some(to), reason, actor, None)?;
    Ok(json!({"job_id": job_id, "from": state, "to": to, "note": if action == "retry" { "a retry creates a new budget reservation; the earlier uncertain reservation stays counted" } else { "" }}))
}

/// Scheduled entry from `ccmem maintenance` (only called when all gates are enabled).
pub fn maintenance_tick(ctx: &Ctx, p: &Project) -> Result<Value> {
    let enc = enqueue_encode(ctx, p, false, None)?;
    let cons = if ctx.config.consolidation.enabled { enqueue_consolidate(ctx, p, false)? } else { json!("consolidation disabled") };
    let ran = run(ctx, p, &RunOpts { scheduled: true, max_jobs: ctx.config.encoding.max_jobs_per_maintenance as usize, job_id: None })?;
    Ok(json!({"enqueue_encode": enc["enqueued"], "enqueue_consolidate": cons, "run": ran}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn backoff_is_deterministic_and_grows() {
        assert_eq!(super::backoff_secs("job-x", 1), super::backoff_secs("job-x", 1));
        assert!(super::backoff_secs("job-x", 2) > super::backoff_secs("job-x", 1) - 30);
    }
}
