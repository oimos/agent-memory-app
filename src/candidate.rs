//! Phase 4: rule-based improvement candidates from telemetry + replay comparisons.
//! Candidates are proposals only: activation is an explicit user action with invariant
//! checks, a rollback pointer and change_log audit. No source code or live Claude settings
//! are ever edited; `advice` candidates cannot be activated at all.

use crate::app::Ctx;
use crate::error::Code;
use crate::registry::Project;
use crate::retrieval::Strategy;
use crate::store::{ProjectDb, record_change};
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;

pub const ACTIVATABLE_SETTINGS: &[&str] = &["retrieval.strategy"];

const COLS: &str = "candidate_id, kind, created_at, signal, hypothesis, proposal, metric_target, risk, eval_refs, status, reviewer, decision_at, rollback_pointer, generation_id";

fn row_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let parse = |s: Option<String>| s.and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or(Value::Null);
    Ok(json!({
        "candidate_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "created_at": r.get::<_, String>(2)?,
        "signal": parse(r.get(3)?), "hypothesis": r.get::<_, String>(4)?, "proposal": parse(r.get(5)?),
        "metric_target": r.get::<_, Option<String>>(6)?, "risk": r.get::<_, Option<String>>(7)?, "eval_refs": parse(r.get(8)?),
        "status": r.get::<_, String>(9)?, "reviewer": r.get::<_, Option<String>>(10)?, "decision_at": r.get::<_, Option<String>>(11)?,
        "rollback_pointer": parse(r.get(12)?), "generation_id": r.get::<_, Option<String>>(13)?,
    }))
}

fn get(conn: &Connection, id: &str) -> Result<Value> {
    conn.query_row(&format!("SELECT {COLS} FROM candidates WHERE candidate_id=?1"), [id], row_json)
        .optional()?
        .ok_or_else(|| crate::error::app_err(Code::NotFound, format!("candidate {id} not found")))
}

#[allow(clippy::too_many_arguments)]
fn insert(conn: &Connection, kind: &str, signal: &Value, hypothesis: &str, proposal: &Value, metric: &str, risk: &str, eval_refs: &Value, generation: Option<&str>) -> Result<Option<String>> {
    let id = format!("cand-{}", util::short_hash(format!("{kind}|{proposal}|{eval_refs}").as_bytes(), 12));
    let n = conn.execute(
        &format!("INSERT OR IGNORE INTO candidates({COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'proposed',NULL,NULL,NULL,?10)"),
        params![id, kind, util::now_ts(), signal.to_string(), hypothesis, proposal.to_string(), metric, risk, eval_refs.to_string(), generation],
    )?;
    Ok(if n > 0 { Some(id) } else { None })
}

pub fn propose(ctx: &Ctx, project: &Project, from_compare: Option<&Path>, min_repeats: i64, actor: &str) -> Result<Value> {
    let db = ProjectDb::open(project, 5000)?;
    let conn = &db.conn;
    let active = db.active_generation()?;
    let mut created = Vec::new();
    let mut skipped = Vec::new();
    // 1. Repeated zero-result searches (keyed hash only; no query text).
    let mut st = conn.prepare("SELECT query_hash, count(*) FROM retrieval_ops WHERE command='search' AND result_count=0 AND status='ok' AND query_hash IS NOT NULL GROUP BY query_hash HAVING count(*) >= ?1 ORDER BY 2 DESC, 1 LIMIT 20")?;
    let zero: Vec<(String, i64)> = st.query_map([min_repeats], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (h, n) in zero {
        let sig = json!({"rule": "repeated_zero_result_search", "query_hash": h, "count": n});
        let prop = json!({"type": "advice", "suggest": "add aliases / short-query fallback / mixed-language matching in a development branch", "validate_with": "labeled replay incl. held_out cases"});
        match insert(
            conn,
            "advice",
            &sig,
            &format!("Search hash {h} returned no results {n} times; vocabulary or short-query mismatch may hide existing evidence."),
            &prop,
            "hit_at_k / zero_result_rate on held_out",
            "low (advice only; nothing is applied)",
            &json!([]),
            None,
        )? {
            Some(id) => created.push(id),
            None => skipped.push(format!("zero-result {h}: already proposed")),
        }
    }
    // 2. Repeated explicit reads of the same event → pin a linked current item.
    let mut st = conn.prepare("SELECT h.event_id, count(*) FROM retrieval_hits h JOIN retrieval_ops o ON o.op_id=h.op_id WHERE o.command='read' AND h.event_id IS NOT NULL GROUP BY h.event_id HAVING count(*) >= ?1 ORDER BY 2 DESC, 1 LIMIT 20")?;
    let reads: Vec<(String, i64)> = st.query_map([min_repeats], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (ev, n) in reads {
        let item: Option<String> = conn
            .query_row(
                "SELECT m.item_id FROM evidence_links l JOIN memory_items m ON m.generation_id=l.generation_id AND m.item_id=l.derived_id
                 WHERE l.generation_id=?1 AND l.derived_kind='item' AND l.event_id=?2 AND m.state='active' AND m.pinned=0
                 AND m.status NOT IN ('superseded','rejected','disputed') ORDER BY m.item_id LIMIT 1",
                params![active, ev],
                |r| r.get(0),
            )
            .optional()?;
        let Some(item) = item else {
            skipped.push(format!("read {ev} x{n}: no unpinned current item linked in {active}"));
            continue;
        };
        let sig = json!({"rule": "repeated_explicit_read", "event_id": ev, "reads": n});
        let prop = json!({"type": "memory_pin", "item_id": item, "generation_id": active});
        match insert(
            conn,
            "memory_pin",
            &sig,
            &format!("Event {ev} was explicitly read {n} times; pinning its source-linked item may save lookups."),
            &prop,
            "repeated reads of the event; working-set token cost",
            "medium: increases working-set size; verify item is still current",
            &json!([]),
            Some(&active),
        )? {
            Some(id) => created.push(id),
            None => skipped.push(format!("pin {item}: already proposed")),
        }
    }
    // 3. Replay comparison win → reviewed retrieval strategy setting.
    if let Some(dir) = from_compare {
        let text = std::fs::read_to_string(dir.join("compare.json")).map_err(|e| crate::error::app_err(Code::NotFound, format!("{}: {e}", dir.join("compare.json").display())))?;
        let cmp: Value = serde_json::from_str(&text)?;
        let cand_strategy = cmp["candidate"]["strategy"].as_str().unwrap_or("");
        let improved = cmp["gates"].as_array().into_iter().flatten().any(|g| g["gate"] == "hit_or_recall_improved" && g["passed"] == true);
        if cmp["compatible"] != true {
            skipped.push("compare: runs are incomparable; no candidate".into());
        } else if cmp["kind"] != "replay" || Strategy::parse(cand_strategy).is_err() || cmp["baseline"]["strategy"] == cmp["candidate"]["strategy"] {
            skipped.push("compare: not a replay strategy comparison".into());
        } else if !improved {
            skipped.push("compare: candidate did not improve hit/recall; no candidate".into());
        } else {
            let failed: Vec<String> = cmp["gates"].as_array().into_iter().flatten().filter(|g| g["passed"] != true).filter_map(|g| g["gate"].as_str().map(String::from)).collect();
            let refs = json!([cmp["baseline"]["run_id"], cmp["candidate"]["run_id"], cmp["compare_id"]]);
            let sig = json!({"rule": "replay_compare_win", "compare_id": cmp["compare_id"], "metric_deltas": {"hit_at_k": cmp["metric_deltas"]["hit_at_k"], "recall_at_k": cmp["metric_deltas"]["recall_at_k"]}, "cases": cmp["cases"]});
            let prop = json!({"type": "setting", "key": "retrieval.strategy", "value": cand_strategy});
            let risk =
                if failed.is_empty() { "low: per-project setting, reversible; replay on held_out before activation".to_string() } else { format!("review: gates not passed: {}", failed.join(", ")) };
            match insert(
                conn,
                "setting",
                &sig,
                &format!("Strategy {cand_strategy} improved hit/recall over {} on the frozen dataset.", cmp["baseline"]["strategy"].as_str().unwrap_or("?")),
                &prop,
                "hit_at_k / recall_at_k (held_out)",
                &risk,
                &refs,
                None,
            )? {
                Some(id) => created.push(id),
                None => skipped.push("strategy candidate already proposed for this comparison".into()),
            }
        }
    }
    let _ = (ctx, actor);
    Ok(json!({"created": created, "skipped": skipped, "note": "Candidates are proposals; review with `ccmem candidate show ID` and activate explicitly."}))
}

pub fn list(project: &Project) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    let mut st = db.conn.prepare(&format!("SELECT {COLS} FROM candidates ORDER BY created_at DESC, candidate_id"))?;
    let v = st.query_map([], row_json)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!(v))
}

pub fn show(project: &Project, id: &str) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    get(&db.conn, id)
}

fn require_reason(reason: &str) -> Result<()> {
    if reason.trim().is_empty() {
        crate::bail_code!(Code::Usage, "--reason is required for candidate decisions (audit)");
    }
    Ok(())
}

pub fn activate(ctx: &Ctx, project: &Project, id: &str, reason: &str, actor: &str) -> Result<Value> {
    require_reason(reason)?;
    let db = ProjectDb::open(project, 5000)?;
    let conn = &db.conn;
    let c = get(conn, id)?;
    if c["status"] != "proposed" {
        crate::bail_code!(Code::Conflict, "candidate {id} is {}; only proposed candidates can be activated", c["status"].as_str().unwrap_or("?"));
    }
    let p = &c["proposal"];
    let tx = conn.unchecked_transaction()?;
    let (pointer, applied) = match c["kind"].as_str().unwrap_or("") {
        "setting" => {
            let key = p["key"].as_str().unwrap_or("");
            let value = p["value"].as_str().unwrap_or("");
            if !ACTIVATABLE_SETTINGS.contains(&key) {
                crate::bail_code!(Code::PolicyBlocked, "setting '{key}' is not activatable via candidates");
            }
            Strategy::parse(value)?;
            let refs: Vec<String> = c["eval_refs"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
            if refs.is_empty() {
                crate::bail_code!(Code::Conflict, "setting candidates require replay evidence (eval_refs)");
            }
            for r in &refs {
                let ok: Option<String> = tx.query_row("SELECT status FROM eval_runs WHERE run_id=?1", [r], |x| x.get(0)).optional()?;
                if ok.is_none() {
                    crate::bail_code!(Code::Conflict, "referenced evaluation run {r} is not recorded in this project");
                }
            }
            let prior: Option<String> = tx.query_row("SELECT value FROM project_settings WHERE key=?1", [key], |r| r.get(0)).optional()?;
            let ch = record_change(&tx, "setting_activated", key, prior.as_deref(), Some(value), reason, actor, Some(&json!({"candidate_id": id, "eval_refs": refs}).to_string()))?;
            tx.execute(
                "INSERT INTO project_settings(key, value, updated_at, change_id) VALUES (?1,?2,?3,?4) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at, change_id=excluded.change_id",
                params![key, value, util::now_ts(), ch],
            )?;
            (json!({"kind": "setting", "key": key, "prior": prior, "applied": value, "change_id": ch}), json!({"key": key, "value": value, "prior": prior}))
        }
        "memory_pin" => {
            let item = p["item_id"].as_str().unwrap_or("");
            let generation = p["generation_id"].as_str().unwrap_or("");
            if generation != db.active_generation()? {
                crate::bail_code!(Code::Conflict, "candidate targets generation {generation}, which is no longer active; propose again");
            }
            let row: Option<(i64, String, String)> = tx
                .query_row("SELECT pinned, state, status FROM memory_items WHERE generation_id=?1 AND item_id=?2", params![generation, item], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            let Some((pinned, state, status)) = row else {
                crate::bail_code!(Code::Conflict, "item {item} no longer exists in {generation}");
            };
            if state != "active" || matches!(status.as_str(), "superseded" | "rejected" | "disputed") || pinned != 0 {
                crate::bail_code!(Code::Conflict, "item {item} is not an unpinned current item (state={state}, status={status}, pinned={pinned})");
            }
            let links: i64 = tx.query_row("SELECT count(*) FROM evidence_links WHERE generation_id=?1 AND derived_kind='item' AND derived_id=?2", params![generation, item], |r| r.get(0))?;
            if links == 0 {
                crate::bail_code!(Code::Integrity, "item {item} has no evidence links; refusing to pin");
            }
            tx.execute("UPDATE memory_items SET pinned=1, version=version+1 WHERE generation_id=?1 AND item_id=?2", params![generation, item])?;
            let ch = record_change(&tx, "item_pinned", item, Some("pinned=0"), Some("pinned=1"), reason, actor, Some(&json!({"candidate_id": id}).to_string()))?;
            crate::memory::refresh_active_working_sets(ctx, &tx)?;
            (json!({"kind": "memory_pin", "item_id": item, "generation_id": generation, "prior_pinned": 0, "change_id": ch}), json!({"item_id": item, "pinned": true}))
        }
        "advice" => crate::bail_code!(Code::Conflict, "advice candidates cannot be activated: implement the change in a development branch, replay against the frozen dataset, then review"),
        other => crate::bail_code!(Code::Conflict, "unknown candidate kind '{other}'"),
    };
    tx.execute("UPDATE candidates SET status='activated', reviewer=?2, decision_at=?3, rollback_pointer=?4 WHERE candidate_id=?1", params![id, actor, util::now_ts(), pointer.to_string()])?;
    record_change(&tx, "candidate_activated", id, Some("proposed"), Some("activated"), reason, actor, Some(&pointer.to_string()))?;
    tx.commit()?;
    Ok(json!({"candidate_id": id, "status": "activated", "applied": applied, "rollback_pointer": pointer}))
}

pub fn rollback(ctx: &Ctx, project: &Project, id: &str, reason: &str, actor: &str) -> Result<Value> {
    require_reason(reason)?;
    let db = ProjectDb::open(project, 5000)?;
    let conn = &db.conn;
    let c = get(conn, id)?;
    if c["status"] != "activated" {
        crate::bail_code!(Code::Conflict, "candidate {id} is {}; only activated candidates can be rolled back", c["status"].as_str().unwrap_or("?"));
    }
    let rp = &c["rollback_pointer"];
    let tx = conn.unchecked_transaction()?;
    match rp["kind"].as_str().unwrap_or("") {
        "setting" => {
            let key = rp["key"].as_str().unwrap_or("");
            let cur: Option<String> = tx.query_row("SELECT value FROM project_settings WHERE key=?1", [key], |r| r.get(0)).optional()?;
            if cur.as_deref() != rp["applied"].as_str() {
                crate::bail_code!(Code::Conflict, "setting {key} changed since activation (now {cur:?}); refusing to overwrite");
            }
            let ch = record_change(&tx, "setting_rolled_back", key, cur.as_deref(), rp["prior"].as_str(), reason, actor, Some(&json!({"candidate_id": id}).to_string()))?;
            match rp["prior"].as_str() {
                Some(prior) => {
                    tx.execute("UPDATE project_settings SET value=?2, updated_at=?3, change_id=?4 WHERE key=?1", params![key, prior, util::now_ts(), ch])?;
                }
                None => {
                    tx.execute("DELETE FROM project_settings WHERE key=?1", [key])?;
                }
            }
        }
        "memory_pin" => {
            let item = rp["item_id"].as_str().unwrap_or("");
            let generation = rp["generation_id"].as_str().unwrap_or("");
            let n = tx.execute("UPDATE memory_items SET pinned=0, version=version+1 WHERE generation_id=?1 AND item_id=?2 AND pinned=1", params![generation, item])?;
            if n == 0 {
                crate::bail_code!(Code::Conflict, "item {item} is no longer pinned in {generation}; nothing to roll back");
            }
            record_change(&tx, "item_unpinned", item, Some("pinned=1"), Some("pinned=0"), reason, actor, Some(&json!({"candidate_id": id}).to_string()))?;
            crate::memory::refresh_active_working_sets(ctx, &tx)?;
        }
        other => crate::bail_code!(Code::Conflict, "candidate has no usable rollback pointer ({other})"),
    }
    tx.execute("UPDATE candidates SET status='rolled_back', reviewer=?2, decision_at=?3 WHERE candidate_id=?1", params![id, actor, util::now_ts()])?;
    record_change(&tx, "candidate_rolled_back", id, Some("activated"), Some("rolled_back"), reason, actor, Some(&rp.to_string()))?;
    tx.commit()?;
    Ok(json!({"candidate_id": id, "status": "rolled_back", "restored": rp}))
}

pub fn reject(project: &Project, id: &str, reason: &str, actor: &str) -> Result<Value> {
    require_reason(reason)?;
    let db = ProjectDb::open(project, 5000)?;
    let c = get(&db.conn, id)?;
    if c["status"] != "proposed" {
        crate::bail_code!(Code::Conflict, "candidate {id} is {}; only proposed candidates can be rejected", c["status"].as_str().unwrap_or("?"));
    }
    let tx = db.conn.unchecked_transaction()?;
    tx.execute("UPDATE candidates SET status='rejected', reviewer=?2, decision_at=?3 WHERE candidate_id=?1", params![id, actor, util::now_ts()])?;
    record_change(&tx, "candidate_rejected", id, Some("proposed"), Some("rejected"), reason, actor, None)?;
    tx.commit()?;
    Ok(json!({"candidate_id": id, "status": "rejected"}))
}
