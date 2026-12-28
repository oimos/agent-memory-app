//! Derived-memory generations (Phase 3): staged candidates, validation, atomic activation,
//! rollback, deterministic working sets, transparent admission score, purge invalidation
//! and FTS rebuild. Raw L2 records are never modified here except by explicit `purge`.

use crate::app::Ctx;
use crate::context;
use crate::error::Code;
use crate::provider::{ValidOutput, looks_secret};
use crate::registry::Project;
use crate::store::{ProjectDb, record_change};
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub const ADMISSION_VERSION: &str = "admission-v1";
pub const WORKING_SET_VERSION: &str = "working-set-v1";

/// Return the staged candidate generation based on the current active one, creating it
/// (as a copy of the active generation's derived rows) if needed.
pub fn staged_candidate(conn: &Connection, actor: &str) -> Result<String> {
    let active: String = conn.query_row("SELECT value FROM project_meta WHERE key='active_generation'", [], |r| r.get(0)).optional()?.unwrap_or_else(|| "gen-0".into());
    if let Some(g) = conn
        .query_row(
            "SELECT generation_id FROM derived_generations WHERE status='staged' AND parent_id=?1 AND kind='model_candidate' ORDER BY created_at DESC, generation_id DESC LIMIT 1",
            [&active],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(g);
    }
    let gen_id = format!("gen-{}", util::short_hash(format!("{active}|{}|{}", util::now_ts(), util::random_token()).as_bytes(), 10));
    conn.execute(
        "INSERT INTO derived_generations(generation_id, parent_id, kind, created_at, code_version, status, prompt_versions)
         VALUES (?1, ?2, 'model_candidate', ?3, ?4, 'staged', ?5)",
        params![gen_id, active, util::now_ts(), util::CODE_VERSION, json!({"encode": crate::provider::ENCODE_PROMPT_VERSION, "consolidate": crate::provider::CONSOLIDATE_PROMPT_VERSION}).to_string()],
    )?;
    copy_generation(conn, &active, &gen_id)?;
    record_change(conn, "generation_staged", &gen_id, Some(&active), Some("staged"), "candidate generation created for model job output", actor, None)?;
    Ok(gen_id)
}

fn copy_generation(conn: &Connection, from: &str, to: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO memory_items(item_id, generation_id, kind, topic, statement, status, confidence, origin, effective_at, last_verified, expires_at, pinned, state, supersedes, conflicts, version, created_at, source_digest)
         SELECT item_id, ?2, kind, topic, statement, status, confidence, origin, effective_at, last_verified, expires_at, pinned, state, supersedes, conflicts, version, created_at, source_digest FROM memory_items WHERE generation_id=?1",
        params![from, to],
    )?;
    conn.execute(
        "INSERT INTO summaries(summary_id, generation_id, session_id, text, time_start, time_end, source_digest, origin)
         SELECT summary_id, ?2, session_id, text, time_start, time_end, source_digest, origin FROM summaries WHERE generation_id=?1",
        params![from, to],
    )?;
    conn.execute(
        "INSERT INTO evidence_links(generation_id, derived_kind, derived_id, event_id, relation, range_json)
         SELECT ?2, derived_kind, derived_id, event_id, relation, range_json FROM evidence_links WHERE generation_id=?1",
        params![from, to],
    )?;
    Ok(())
}

/// Write validated provider output into a staged generation. Returns item IDs written.
pub fn write_output(conn: &Connection, gen_id: &str, job_id: &str, session: Option<&str>, out: &ValidOutput, model: &str, chunk_chars: usize) -> Result<Value> {
    let mut written = Vec::new();
    let mut superseded = Vec::new();
    let mut disputed = Vec::new();
    let origin = format!("model:{model}:job:{job_id}");
    for it in &out.items {
        // Evidence: direct events plus the evidence of referenced source items.
        let mut evidence = it.evidence.clone();
        for si in &it.source_items {
            let mut st = conn.prepare_cached("SELECT event_id FROM evidence_links WHERE generation_id=?1 AND derived_kind='item' AND derived_id=?2")?;
            for e in st.query_map(params![gen_id, si], |r| r.get::<_, String>(0))? {
                evidence.push(e?);
            }
        }
        evidence.sort();
        evidence.dedup();
        if evidence.is_empty() {
            continue;
        }
        let item_id = format!("itm-{}", util::short_hash(format!("{}|{}|{}", it.statement, it.topic.as_deref().unwrap_or(""), evidence.join(",")).as_bytes(), 16));
        // Model output is never trusted as accepted policy: confidence is labelled model-derived.
        let status = if it.status == "accepted" && it.source_items.is_empty() { "accepted" } else { it.status.as_str() };
        let n = conn.execute(
            "INSERT OR IGNORE INTO memory_items(item_id, generation_id, kind, topic, statement, status, confidence, origin, effective_at, last_verified, state, supersedes, conflicts, created_at, source_digest)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'active',?11,?12,?13,?14)",
            params![
                item_id, gen_id, it.kind, it.topic, it.statement, status, format!("model_derived:{}", it.confidence), origin, it.effective_at,
                util::now_ts(), json!(it.supersedes).to_string(), json!(it.conflicts).to_string(), util::now_ts(), util::short_hash(evidence.join(",").as_bytes(), 16)
            ],
        )?;
        if n == 0 {
            // Same statement/evidence already present: a consolidation may re-assert it with a new status.
            let prev: Option<String> = conn.query_row("SELECT status FROM memory_items WHERE generation_id=?1 AND item_id=?2", params![gen_id, item_id], |r| r.get(0)).optional()?;
            match prev {
                Some(p) if p != status && !it.source_items.is_empty() => {
                    conn.execute("UPDATE memory_items SET status=?3, version=version+1, last_verified=?4 WHERE generation_id=?1 AND item_id=?2", params![gen_id, item_id, status, util::now_ts()])?;
                    record_change(conn, "item_status_changed", &item_id, Some(&p), Some(status), "consolidation (candidate; requires activation)", &origin, None)?;
                }
                Some(_) if !it.source_items.is_empty() => {}
                _ => continue,
            }
        }
        for e in &evidence {
            conn.execute("INSERT OR IGNORE INTO evidence_links(generation_id, derived_kind, derived_id, event_id, relation) VALUES (?1,'item',?2,?3,'extracted_from')", params![gen_id, item_id, e])?;
        }
        if let Some(t) = &it.topic {
            conn.execute("INSERT OR IGNORE INTO topics(name, created_at) VALUES (?1, ?2)", params![t, util::now_ts()])?;
        }
        for old in &it.supersedes {
            let n = conn.execute("UPDATE memory_items SET status='superseded', version=version+1 WHERE generation_id=?1 AND item_id=?2 AND status!='superseded'", params![gen_id, old])?;
            if n > 0 {
                superseded.push(old.clone());
                record_change(conn, "item_superseded", old, None, Some(&item_id), "consolidation (candidate; requires activation)", &origin, None)?;
            }
        }
        for c in &it.conflicts {
            let n =
                conn.execute("UPDATE memory_items SET status='disputed', version=version+1 WHERE generation_id=?1 AND item_id=?2 AND status NOT IN ('superseded','disputed')", params![gen_id, c])?;
            if n > 0 {
                disputed.push(c.clone());
            }
        }
        written.push(item_id);
    }
    let mut summary_id = None;
    if let Some((text, ids)) = &out.summary {
        let sid = format!("sum-{}", util::short_hash(format!("{text}|{}", ids.join(",")).as_bytes(), 16));
        let (ts0, ts1): (Option<String>, Option<String>) = if ids.is_empty() {
            (None, None)
        } else {
            let q = format!("SELECT min(ts), max(ts) FROM events WHERE event_id IN ({})", ids.iter().map(|_| "?").collect::<Vec<_>>().join(","));
            conn.query_row(&q, rusqlite::params_from_iter(ids.iter()), |r| Ok((r.get(0)?, r.get(1)?)))?
        };
        conn.execute(
            "INSERT OR IGNORE INTO summaries(summary_id, generation_id, session_id, text, time_start, time_end, source_digest, origin) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![sid, gen_id, session, text, ts0, ts1, util::short_hash(ids.join(",").as_bytes(), 16), origin],
        )?;
        for e in ids {
            conn.execute("INSERT OR IGNORE INTO evidence_links(generation_id, derived_kind, derived_id, event_id, relation) VALUES (?1,'summary',?2,?3,'summarizes')", params![gen_id, sid, e])?;
        }
        crate::index::index_summary(conn, &sid, ts1.as_deref(), &format!("[summary] {text}"), chunk_chars)?;
        summary_id = Some(sid);
    }
    Ok(json!({"generation_id": gen_id, "items_written": written, "superseded": superseded, "disputed": disputed, "summary_id": summary_id, "rejected": out.rejected}))
}

/// Transparent admission score (v1). Components are exposed for review.
pub fn admission(conn: &Connection, item_id: &str, status: &str, statement: &str, pinned: bool, stale: bool) -> Result<Value> {
    let since = util::ts(util::now() - chrono::Duration::days(30));
    let (freq, last): (i64, Option<String>) =
        conn.query_row("SELECT count(*), max(ts) FROM item_access WHERE item_id=?1 AND ts>=?2 AND kind IN ('context','read','pin')", params![item_id, since], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let recency = last.and_then(|l| util::parse_time(&l).ok()).map(|t| (-((util::now() - t).num_hours().max(0) as f64 / 24.0) / 14.0).exp()).unwrap_or(0.0);
    let status_w = match status {
        "accepted" | "current" => 1.0,
        "tested" => 0.8,
        "proposed" | "candidate" => 0.5,
        "unknown" => 0.3,
        "disputed" => 0.2,
        _ => 0.1,
    };
    let freshness = if stale { 0.5 } else { 1.0 };
    let tokens = util::estimate_tokens(statement) as f64;
    let usage = 0.5 + 0.3 * (freq.min(10) as f64 / 10.0) + 0.2 * recency;
    let score = status_w * freshness * usage - 0.001 * tokens + if pinned { 1.0 } else { 0.0 };
    Ok(json!({
        "version": ADMISSION_VERSION,
        "formula": "status_weight*freshness*(0.5+0.3*min(access_30d,10)/10+0.2*exp(-days_since_access/14)) - 0.001*est_tokens + 1.0*pinned",
        "status_weight": status_w, "freshness": freshness, "access_30d": freq, "recency": (recency * 1000.0).round() / 1000.0,
        "est_tokens": tokens, "pinned": pinned, "score": (score * 1000.0).round() / 1000.0
    }))
}

/// Deterministically (re)build topic working sets for a generation, bounded by tokens.
pub fn build_working_sets(ctx: &Ctx, conn: &Connection, gen_id: &str) -> Result<Vec<Value>> {
    let max_tokens = ctx.config.memory.working_set_max_tokens.max(100);
    let topics: Vec<String> = {
        let mut st = conn.prepare("SELECT DISTINCT topic FROM memory_items WHERE generation_id=?1 AND topic IS NOT NULL AND state='active' ORDER BY topic")?;
        st.query_map([gen_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    conn.execute("DELETE FROM working_sets WHERE generation_id=?1", [gen_id])?;
    let parent: Option<String> = conn.query_row("SELECT parent_id FROM derived_generations WHERE generation_id=?1", [gen_id], |r| r.get(0)).optional()?.flatten();
    let mut out = Vec::new();
    for t in topics {
        let items = context::load_items(conn, gen_id, Some(&t), false)?;
        let mut scored: Vec<(f64, context::Item)> = Vec::new();
        for it in items {
            let a = admission(conn, &it.item_id, &it.status, &it.statement, it.pinned, it.stale)?;
            scored.push((a["score"].as_f64().unwrap_or(0.0), it));
        }
        // Current knowledge first (by score), historical (superseded) last, stable ties.
        scored.sort_by(|a, b| (a.1.status == "superseded").cmp(&(b.1.status == "superseded")).then(b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)).then(a.1.item_id.cmp(&b.1.item_id)));
        let mut text = format!("# Working set: {t} ({WORKING_SET_VERSION}; quoted derived data, verify evidence)\n");
        let mut ids = Vec::new();
        for (_, it) in &scored {
            let line = context::render_item(it, 400) + "\n";
            if util::estimate_tokens(&text) + util::estimate_tokens(&line) > max_tokens {
                break;
            }
            text.push_str(&line);
            ids.push(it.item_id.clone());
        }
        let prev: Option<(i64, String)> = match &parent {
            Some(p) => conn.query_row("SELECT version, text FROM working_sets WHERE generation_id=?1 AND topic=?2", params![p, t], |r| Ok((r.get(0)?, r.get(1)?))).optional()?,
            None => None,
        };
        let version = match prev {
            Some((v, ref pt)) if *pt == text => v,
            Some((v, _)) => v + 1,
            None => 1,
        };
        let est = util::estimate_tokens(&text) as i64;
        conn.execute(
            "INSERT INTO working_sets(generation_id, topic, version, text, estimated_tokens, item_ids, built_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![gen_id, t, version, text, est, json!(ids).to_string(), util::now_ts()],
        )?;
        out.push(json!({"topic": t, "version": version, "items": ids.len(), "estimated_tokens": est}));
    }
    Ok(out)
}

/// Validation used before activation/rollback. Returns problems (empty = ok).
pub fn validate_generation(conn: &Connection, gen_id: &str) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let missing: i64 = conn.query_row(
        "SELECT count(*) FROM evidence_links l JOIN memory_items m ON m.item_id=l.derived_id AND m.generation_id=l.generation_id
         WHERE l.generation_id=?1 AND l.derived_kind='item' AND m.state='active' AND NOT EXISTS (SELECT 1 FROM events e WHERE e.event_id=l.event_id)",
        [gen_id],
        |r| r.get(0),
    )?;
    if missing > 0 {
        problems.push(format!("{missing} active item evidence links point to missing (purged?) events"));
    }
    let missing_s: i64 = conn.query_row(
        "SELECT count(*) FROM evidence_links l WHERE l.generation_id=?1 AND l.derived_kind='summary' AND NOT EXISTS (SELECT 1 FROM events e WHERE e.event_id=l.event_id)
           AND EXISTS (SELECT 1 FROM summaries s WHERE s.generation_id=l.generation_id AND s.summary_id=l.derived_id)",
        [gen_id],
        |r| r.get(0),
    )?;
    if missing_s > 0 {
        problems.push(format!("{missing_s} summary evidence links point to missing events"));
    }
    let no_ev: i64 = conn.query_row(
        "SELECT count(*) FROM memory_items m WHERE m.generation_id=?1 AND m.state='active' AND NOT EXISTS (SELECT 1 FROM evidence_links l WHERE l.generation_id=m.generation_id AND l.derived_id=m.item_id)",
        [gen_id],
        |r| r.get(0),
    )?;
    if no_ev > 0 {
        problems.push(format!("{no_ev} active items without evidence links"));
    }
    let mut st = conn.prepare("SELECT item_id, statement FROM memory_items WHERE generation_id=?1 AND state='active'")?;
    for r in st.query_map([gen_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, s) = r?;
        if looks_secret(&s) {
            problems.push(format!("item {id} contains secret-like content"));
        }
    }
    Ok(problems)
}

fn gen_row(conn: &Connection, gen_id: &str) -> Result<(String, String, Option<String>)> {
    conn.query_row("SELECT kind, status, parent_id FROM derived_generations WHERE generation_id=?1", [gen_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?
        .ok_or_else(|| crate::error::app_err(Code::NotFound, format!("generation {gen_id} not found")))
}

fn corpus_state(conn: &Connection) -> Result<(i64, String)> {
    let cutoff: i64 = conn.query_row("SELECT coalesce(max(id),0) FROM events", [], |r| r.get(0))?;
    let mut h = blake3::Hasher::new();
    let mut st = conn.prepare("SELECT event_id, content_hash FROM events ORDER BY id")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (a, b) = r?;
        h.update(a.as_bytes());
        h.update(b"\0");
        h.update(b.as_bytes());
        h.update(b"\n");
    }
    Ok((cutoff, h.finalize().to_hex().to_string()))
}

/// Switch the active generation atomically after validation. Used by activate and rollback.
fn switch_to(ctx: &Ctx, db: &mut ProjectDb, target: &str, kind: &str, actor: &str, reason: &str) -> Result<Value> {
    let tx = db.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (gkind, status, _parent) = gen_row(&tx, target)?;
    if gkind == "manual_overlay" {
        crate::bail_code!(Code::Usage, "the manual overlay cannot be activated");
    }
    let prior: String = tx.query_row("SELECT value FROM project_meta WHERE key='active_generation'", [], |r| r.get(0)).optional()?.unwrap_or_else(|| "gen-0".into());
    if prior == target {
        crate::bail_code!(Code::Conflict, "generation {target} is already active");
    }
    if kind == "activate" && status != "staged" {
        crate::bail_code!(Code::Conflict, "generation {target} is {status}; only staged generations can be activated (use rollback for older ones)");
    }
    if status == "rejected" {
        crate::bail_code!(Code::Conflict, "generation {target} was rejected");
    }
    let problems = validate_generation(&tx, target)?;
    if !problems.is_empty() {
        crate::bail_code!(Code::Integrity, "generation {target} failed validation (purged evidence cannot be resurrected): {}", problems.join("; "));
    }
    let ws = build_working_sets(ctx, &tx, target)?;
    let (cutoff, digest) = corpus_state(&tx)?;
    let items: i64 = tx.query_row("SELECT count(*) FROM memory_items WHERE generation_id=?1 AND state='active'", [target], |r| r.get(0))?;
    let manifest = json!({
        "generation_id": target, "parent_id": prior, "corpus_cutoff_rowid": cutoff, "corpus_digest": digest, "items_active": items,
        "working_sets": ws, "config_hash": ctx.config.hash(), "code_version": util::CODE_VERSION, "admission": ADMISSION_VERSION,
        "working_set_builder": WORKING_SET_VERSION, "validated_at": util::now_ts(), "switch": kind
    });
    util::failpoint("activate_before_pointer");
    tx.execute("UPDATE derived_generations SET status='inactive' WHERE generation_id=?1 AND status='active'", [&prior])?;
    tx.execute(
        "UPDATE derived_generations SET status='active', activated_at=?2, corpus_cutoff_rowid=?3, corpus_digest=?4, config_hash=?5, manifest=?6 WHERE generation_id=?1",
        params![target, util::now_ts(), cutoff, digest, ctx.config.hash(), manifest.to_string()],
    )?;
    ProjectDb::set_meta(&tx, "active_generation", target)?;
    let change = record_change(&tx, &format!("generation_{kind}"), target, Some(&prior), Some(target), reason, actor, Some(&digest))?;
    tx.commit()?;
    Ok(json!({"active_generation": target, "prior_generation": prior, "change_id": change, "manifest": manifest}))
}

pub fn activate(ctx: &Ctx, project: &Project, gen_id: &str, actor: &str, reason: &str) -> Result<Value> {
    let mut db = ProjectDb::open(project, 5000)?;
    switch_to(ctx, &mut db, gen_id, "activate", actor, reason)
}

pub fn rollback(ctx: &Ctx, project: &Project, to: Option<&str>, actor: &str, reason: &str) -> Result<Value> {
    if reason.trim().is_empty() {
        crate::bail_code!(Code::Usage, "--reason is required for rollback");
    }
    let mut db = ProjectDb::open(project, 5000)?;
    let active = db.active_generation()?;
    let target = match to {
        Some(t) => t.to_string(),
        None => gen_row(&db.conn, &active)?.2.ok_or_else(|| crate::error::app_err(Code::NotFound, "active generation has no parent to roll back to"))?,
    };
    let v = switch_to(ctx, &mut db, &target, "rollback", actor, reason)?;
    db.conn.execute("UPDATE derived_generations SET status='rolled_back' WHERE generation_id=?1", [&active])?;
    Ok(v)
}

pub fn reject(project: &Project, gen_id: &str, actor: &str, reason: &str) -> Result<Value> {
    let db = ProjectDb::open(project, 5000)?;
    let (_, status, _) = gen_row(&db.conn, gen_id)?;
    if status != "staged" {
        crate::bail_code!(Code::Conflict, "only staged generations can be rejected (status {status})");
    }
    db.conn.execute("UPDATE derived_generations SET status='rejected' WHERE generation_id=?1", [gen_id])?;
    record_change(&db.conn, "generation_rejected", gen_id, Some("staged"), Some("rejected"), reason, actor, None)?;
    Ok(json!({"generation_id": gen_id, "status": "rejected"}))
}

pub fn list(project: &Project) -> Result<Value> {
    let db = ProjectDb::open(project, 2000)?;
    let active = db.active_generation()?;
    let mut st = db.conn.prepare(
        "SELECT g.generation_id, g.parent_id, g.kind, g.status, g.created_at, g.activated_at, g.corpus_cutoff_rowid,
           (SELECT count(*) FROM memory_items m WHERE m.generation_id=g.generation_id AND m.state='active'),
           (SELECT count(*) FROM summaries s WHERE s.generation_id=g.generation_id)
         FROM derived_generations g ORDER BY g.created_at, g.generation_id",
    )?;
    let rows: Vec<Value> = st
        .query_map([], |r| {
            Ok(json!({"generation_id": r.get::<_, String>(0)?, "parent_id": r.get::<_, Option<String>>(1)?, "kind": r.get::<_, String>(2)?, "status": r.get::<_, String>(3)?,
                "created_at": r.get::<_, String>(4)?, "activated_at": r.get::<_, Option<String>>(5)?, "corpus_cutoff_rowid": r.get::<_, i64>(6)?,
                "items": r.get::<_, i64>(7)?, "summaries": r.get::<_, i64>(8)?}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({"active_generation": active, "generations": rows}))
}

/// Review view: candidate vs its parent (added / changed status / removed items).
pub fn diff(project: &Project, gen_id: &str) -> Result<Value> {
    let db = ProjectDb::open(project, 2000)?;
    let (_, status, parent) = gen_row(&db.conn, gen_id)?;
    let parent = parent.unwrap_or_else(|| "gen-0".into());
    let load = |g: &str| -> Result<std::collections::BTreeMap<String, (String, String, Option<String>)>> {
        let mut st = db.conn.prepare("SELECT item_id, status, statement, topic FROM memory_items WHERE generation_id=?1 AND state='active'")?;
        let m = st.query_map([g], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))))?.collect::<rusqlite::Result<_>>()?;
        Ok(m)
    };
    let a = load(&parent)?;
    let b = load(gen_id)?;
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut removed = Vec::new();
    for (id, (st, stmt, topic)) in &b {
        let ev: Vec<String> = {
            let mut s = db.conn.prepare("SELECT event_id FROM evidence_links WHERE generation_id=?1 AND derived_id=?2 ORDER BY event_id")?;
            s.query_map(params![gen_id, id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        match a.get(id) {
            None => added.push(json!({"item_id": id, "status": st, "topic": topic, "statement": stmt, "evidence": ev})),
            Some((pst, _, _)) if pst != st => changed.push(json!({"item_id": id, "from": pst, "to": st, "statement": stmt})),
            _ => {}
        }
    }
    for id in a.keys() {
        if !b.contains_key(id) {
            removed.push(id.clone());
        }
    }
    let problems = validate_generation(&db.conn, gen_id)?;
    Ok(json!({"generation_id": gen_id, "status": status, "parent_id": parent, "added": added, "status_changed": changed, "removed": removed, "validation_problems": problems,
        "note": "Model-derived items are fallible; evidence links do not prove semantic support. Review before `ccmem memory activate`."}))
}

/// Items with admission score components (for review/dashboard).
pub fn items(project: &Project, generation: Option<&str>, topic: Option<&str>) -> Result<Value> {
    let db = ProjectDb::open(project, 2000)?;
    let g = match generation {
        Some(g) => g.to_string(),
        None => db.active_generation()?,
    };
    let its = context::load_items(&db.conn, &g, topic, true)?;
    let mut out = Vec::new();
    for it in its {
        let a = admission(&db.conn, &it.item_id, &it.status, &it.statement, it.pinned, it.stale)?;
        let mut v = serde_json::to_value(&it)?;
        v["admission"] = a;
        out.push(v);
    }
    Ok(json!({"generation_id": g, "items": out}))
}

/// Mark the active generation's working sets for rebuild (e.g. after purge) without a new generation.
pub fn refresh_active_working_sets(ctx: &Ctx, conn: &Connection) -> Result<()> {
    let active: String = conn.query_row("SELECT value FROM project_meta WHERE key='active_generation'", [], |r| r.get(0)).optional()?.unwrap_or_else(|| "gen-0".into());
    build_working_sets(ctx, conn, &active)?;
    Ok(())
}

// ---------------------------------------------------------------- purge

pub struct PurgeArgs<'a> {
    pub session: Option<&'a str>,
    pub before: Option<&'a str>,
    pub expired: bool,
    pub dry_run: bool,
    pub yes: bool,
    pub actor: &'a str,
}

/// Policy purge of L2/L1 for a session or time range. Linked derived items are invalidated in
/// every generation (so rollback cannot resurrect them); snapshots covering purged events are
/// marked unavailable for replay.
pub fn purge(ctx: &Ctx, project: &Project, a: &PurgeArgs) -> Result<Value> {
    let selectors = a.session.is_some() as u8 + a.before.is_some() as u8 + a.expired as u8;
    if selectors != 1 {
        crate::bail_code!(Code::Usage, "choose exactly one of --session, --before, --expired");
    }
    let before = match (a.before, a.expired) {
        (Some(b), _) => Some(util::ts(util::parse_time(b).map_err(|_| crate::error::app_err(Code::Usage, "--before must be RFC3339"))?)),
        (None, true) => Some(util::ts(util::now() - chrono::Duration::days(project.retention_days as i64))),
        _ => None,
    };
    let _lock = crate::lock::try_lock(&project.store.join("sync.lock"), std::time::Duration::from_secs(30))?
        .ok_or_else(|| crate::error::app_err(Code::Conflict, "project is locked by another sync/maintenance run"))?;
    let mut db = ProjectDb::open(project, 5000)?;
    let tx = db.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute("CREATE TEMP TABLE IF NOT EXISTS purge_ev(event_id TEXT PRIMARY KEY, raw_record_id TEXT)", [])?;
    tx.execute("DELETE FROM purge_ev", [])?;
    match (a.session, &before) {
        (Some(s), _) => tx.execute("INSERT INTO purge_ev SELECT event_id, raw_record_id FROM events WHERE session_id=?1", [s])?,
        (None, Some(b)) => tx.execute("INSERT INTO purge_ev SELECT event_id, raw_record_id FROM events WHERE coalesce(ts,'') < ?1", [b])?,
        _ => 0,
    };
    let n_events: i64 = tx.query_row("SELECT count(*) FROM purge_ev", [], |r| r.get(0))?;
    let raw_q = match (a.session, &before) {
        (Some(_), _) => "SELECT count(*) FROM raw_records r WHERE r.source_id IN (SELECT source_id FROM sources WHERE session_id=?1)".to_string(),
        _ => "SELECT count(*) FROM raw_records r WHERE coalesce(r.record_ts, r.captured_at) < ?1".to_string(),
    };
    let sel = a.session.map(|s| s.to_string()).or(before.clone()).unwrap_or_default();
    let n_raw: i64 = tx.query_row(&raw_q, [&sel], |r| r.get(0))?;
    let n_items: i64 =
        tx.query_row("SELECT count(DISTINCT generation_id||'/'||derived_id) FROM evidence_links WHERE derived_kind='item' AND event_id IN (SELECT event_id FROM purge_ev)", [], |r| r.get(0))?;
    let n_docs: i64 = tx.query_row("SELECT count(*) FROM search_docs WHERE event_id IN (SELECT event_id FROM purge_ev)", [], |r| r.get(0))?;
    let counts = json!({"events": n_events, "raw_records": n_raw, "search_docs": n_docs, "derived_items_invalidated": n_items});
    let scope = match (a.session, &before) {
        (Some(s), _) => format!("session:{s}"),
        (None, Some(b)) => format!("before:{b}"),
        _ => unreachable!(),
    };
    if a.dry_run || !a.yes {
        let v = json!({"dry_run": true, "scope": scope, "would_delete": counts, "note": if a.dry_run { "dry run: nothing deleted" } else { "re-run with --yes to delete (irreversible)" }});
        if !a.dry_run && !a.yes {
            return Err(crate::error::app_err(Code::ConfirmationRequired, format!("purge is irreversible; would delete {counts}; re-run with --yes")));
        }
        return Ok(v);
    }
    // Invalidate derived items in all generations (purged evidence cannot be resurrected).
    tx.execute(
        "UPDATE memory_items SET state='invalidated' WHERE EXISTS (SELECT 1 FROM evidence_links l WHERE l.generation_id=memory_items.generation_id AND l.derived_id=memory_items.item_id AND l.event_id IN (SELECT event_id FROM purge_ev))",
        [],
    )?;
    // Summaries derived from purged events are removed (derived data; rebuildable).
    let sums: Vec<String> = {
        let mut st = tx.prepare("SELECT DISTINCT derived_id FROM evidence_links WHERE derived_kind='summary' AND event_id IN (SELECT event_id FROM purge_ev)")?;
        st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for s in &sums {
        crate::index::delete_summary_docs(&tx, s)?;
        tx.execute("DELETE FROM summaries WHERE summary_id=?1", [s])?;
    }
    // FTS rows for purged event docs.
    {
        let docs: Vec<(i64, String)> = {
            let mut st = tx.prepare("SELECT id, text FROM search_docs WHERE event_id IN (SELECT event_id FROM purge_ev)")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
        };
        for (id, text) in docs {
            tx.execute("INSERT INTO docs_fts(docs_fts, rowid, text) VALUES ('delete', ?1, ?2)", params![id, text])?;
            tx.execute("INSERT INTO docs_tri(docs_tri, rowid, text) VALUES ('delete', ?1, ?2)", params![id, text])?;
            tx.execute("DELETE FROM search_docs WHERE id=?1", [id])?;
        }
    }
    tx.execute("DELETE FROM index_pending WHERE ref_id IN (SELECT event_id FROM purge_ev)", [])?;
    tx.execute("DELETE FROM events WHERE event_id IN (SELECT event_id FROM purge_ev)", [])?;
    match (a.session, &before) {
        (Some(s), _) => {
            tx.execute("DELETE FROM events WHERE raw_record_id IN (SELECT record_id FROM raw_records WHERE source_id IN (SELECT source_id FROM sources WHERE session_id=?1))", [s])?;
            tx.execute("DELETE FROM raw_records WHERE source_id IN (SELECT source_id FROM sources WHERE session_id=?1)", [s])?;
        }
        (None, Some(b)) => {
            tx.execute("DELETE FROM events WHERE raw_record_id IN (SELECT record_id FROM raw_records WHERE coalesce(record_ts, captured_at) < ?1)", [b])?;
            tx.execute("DELETE FROM raw_records WHERE coalesce(record_ts, captured_at) < ?1", [b])?;
        }
        _ => {}
    }
    tx.execute("UPDATE snapshots SET status='unavailable', note='source events purged; replay unavailable' WHERE status='ready'", []).ok();
    let pid = util::new_id("prg");
    tx.execute("INSERT INTO purge_log(purge_id, ts, scope, counts, actor) VALUES (?1,?2,?3,?4,?5)", params![pid, util::now_ts(), scope, counts.to_string(), a.actor])?;
    record_change(&tx, "purge", &scope, None, Some(&counts.to_string()), "explicit purge", a.actor, None)?;
    refresh_active_working_sets(ctx, &tx)?;
    tx.commit()?;
    let _ = db.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(
        json!({"purge_id": pid, "scope": scope, "deleted": counts, "note": "Cursors/sources are kept so purged records are not re-imported unless the source file changes; snapshots covering the purged range are marked unavailable."}),
    )
}

// ---------------------------------------------------------------- rebuild

/// Staged FTS rebuild from captured events: build into the live tables inside one
/// transaction, verify counts/integrity, then bump the index generation. Raw data and
/// telemetry are untouched; on failure the transaction rolls back (old index remains).
pub fn rebuild_index(ctx: &Ctx, project: &Project, dry_run: bool, actor: &str) -> Result<Value> {
    let _lock = crate::lock::try_lock(&project.store.join("sync.lock"), std::time::Duration::from_secs(30))?
        .ok_or_else(|| crate::error::app_err(Code::Conflict, "project is locked by another sync/maintenance run"))?;
    let mut db = ProjectDb::open(project, 5000)?;
    let before_docs: i64 = db.conn.query_row("SELECT count(*) FROM search_docs WHERE event_id IS NOT NULL", [], |r| r.get(0))?;
    let events: i64 = db.conn.query_row("SELECT count(*) FROM events", [], |r| r.get(0))?;
    let prior = db.index_generation()?;
    if dry_run {
        // Exact preview of the ccmem-internal reclassification: run it, then roll back.
        let tx = db.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let would = crate::collector::reclassify_ccmem_internal(&tx)?;
        tx.rollback()?;
        return Ok(
            json!({"dry_run": true, "events": events, "current_docs": before_docs, "index_generation": prior, "would_reclassify_internal": would, "next_index_generation": format!("idx-{}", prior.trim_start_matches("idx-").parse::<i64>().unwrap_or(1) + 1)}),
        );
    }
    let started = std::time::Instant::now();
    let tx = db.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let reclassified = crate::collector::reclassify_ccmem_internal(&tx)?;
    let (n_events, n_docs) = crate::index::rebuild_all(&tx, ctx.config.storage.chunk_chars)?;
    util::failpoint_error("rebuild_before_switch")?;
    let problems = crate::index::check(&tx)?;
    let fts_rows: i64 = tx.query_row("SELECT count(*) FROM search_docs", [], |r| r.get(0))?;
    if !problems.is_empty() {
        crate::bail_code!(Code::Integrity, "rebuilt index failed integrity check: {}", problems.join("; "));
    }
    let n: i64 = prior.trim_start_matches("idx-").parse().unwrap_or(1);
    let next = format!("idx-{}", n + 1);
    ProjectDb::set_meta(&tx, "index_generation", &next)?;
    record_change(&tx, "index_rebuild", &next, Some(&prior), Some(&next), "explicit rebuild", actor, None)?;
    tx.commit()?;
    Ok(
        json!({"index_generation": next, "prior": prior, "events": n_events, "internal_reclassified": reclassified, "event_docs": n_docs, "total_docs": fts_rows, "elapsed_ms": started.elapsed().as_millis() as u64}),
    )
}
