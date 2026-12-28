//! Phase 4: frozen snapshots, deterministic replay (zero model calls) and run output.
//! Replay opens the project store read-only, filters by the snapshot cutoff rowid and each
//! case's `as_of` (exclusive), excludes derived summaries and internal events, and records
//! only run metadata (eval_runs) through a separate connection after the read finished.

use crate::app::Ctx;
use crate::dataset::{self, CaseLabels, Dataset};
use crate::error::Code;
use crate::registry::Project;
use crate::retrieval::{self, Query, Strategy};
use crate::store::ProjectDb;
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const RUN_SCHEMA_VERSION: i64 = 1;
/// A generation ID that never exists: replay excludes derived summaries (they may postdate as_of).
pub const NO_SUMMARIES: &str = "__replay_no_summaries__";

// ---------------------------------------------------------------- snapshots

#[derive(Debug, Clone, serde::Serialize)]
pub struct Snapshot {
    pub snapshot_id: String,
    pub created_at: String,
    pub cutoff_rowid: i64,
    pub record_count: i64,
    pub corpus_digest: String,
    pub generation_id: Option<String>,
    pub config: Value,
    pub status: String,
    pub note: Option<String>,
}

fn corpus_digest(conn: &Connection, cutoff: i64) -> Result<(String, i64)> {
    let mut h = blake3::Hasher::new();
    let mut n = 0i64;
    let mut st = conn.prepare("SELECT event_id, content_hash FROM events WHERE id<=?1 ORDER BY id")?;
    let mut rows = st.query([cutoff])?;
    while let Some(r) = rows.next()? {
        let a: String = r.get(0)?;
        let b: String = r.get(1)?;
        h.update(a.as_bytes());
        h.update(b"|");
        h.update(b.as_bytes());
        h.update(b"\n");
        n += 1;
    }
    Ok((h.finalize().to_hex().to_string(), n))
}

/// Digest of the event-document index (chunking/exclusion) for events within the cutoff.
fn index_digest(conn: &Connection, cutoff: i64) -> Result<String> {
    let mut h = blake3::Hasher::new();
    let mut st = conn.prepare("SELECT d.doc_id, d.event_id, d.char_start, d.char_end, d.excluded FROM search_docs d JOIN events e ON e.event_id=d.event_id WHERE e.id<=?1 ORDER BY d.doc_id")?;
    let mut rows = st.query([cutoff])?;
    while let Some(r) = rows.next()? {
        let line = format!("{}|{}|{}|{}|{}\n", r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?);
        h.update(line.as_bytes());
    }
    Ok(h.finalize().to_hex().to_string())
}

/// Digest of the derived items of a generation (used by layered task evaluation).
pub fn items_digest(conn: &Connection, generation: &str) -> Result<String> {
    let mut h = blake3::Hasher::new();
    let mut st = conn.prepare("SELECT item_id, statement, status, version, state, pinned FROM memory_items WHERE generation_id=?1 ORDER BY item_id")?;
    let mut rows = st.query([generation])?;
    while let Some(r) = rows.next()? {
        let line = format!("{}|{}|{}|{}|{}|{}\n", r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?);
        h.update(line.as_bytes());
    }
    Ok(h.finalize().to_hex().to_string())
}

fn row_to_snapshot(r: &rusqlite::Row) -> rusqlite::Result<Snapshot> {
    let cfg: String = r.get(6)?;
    Ok(Snapshot {
        snapshot_id: r.get(0)?,
        created_at: r.get(1)?,
        cutoff_rowid: r.get(2)?,
        record_count: r.get(3)?,
        corpus_digest: r.get(4)?,
        generation_id: r.get(5)?,
        config: serde_json::from_str(&cfg).unwrap_or(Value::Null),
        status: r.get(7)?,
        note: r.get(8)?,
    })
}

const SNAP_COLS: &str = "snapshot_id, created_at, cutoff_rowid, record_count, corpus_digest, generation_id, config, status, note";

pub fn get_snapshot(conn: &Connection, id: &str) -> Result<Option<Snapshot>> {
    Ok(conn.query_row(&format!("SELECT {SNAP_COLS} FROM snapshots WHERE snapshot_id=?1"), [id], row_to_snapshot).optional()?)
}

pub fn snapshot_create(ctx: &Ctx, project: &Project, note: Option<&str>, actor: &str) -> Result<Value> {
    let db = ProjectDb::open(project, 5000)?;
    let conn = &db.conn;
    let cutoff: i64 = conn.query_row("SELECT coalesce(max(id),0) FROM events", [], |r| r.get(0))?;
    if cutoff == 0 {
        crate::bail_code!(Code::Usage, "no captured events to snapshot (run `ccmem sync` first)");
    }
    let pending: i64 = conn.query_row("SELECT count(*) FROM index_pending", [], |r| r.get(0))?;
    if pending > 0 {
        crate::bail_code!(Code::Conflict, "{pending} records are pending indexing; run `ccmem sync` so the frozen index is complete");
    }
    let (digest, count) = corpus_digest(conn, cutoff)?;
    let idx = index_digest(conn, cutoff)?;
    let generation = db.active_generation()?;
    let items = items_digest(conn, &generation)?;
    let cfg = json!({
        "index_generation": db.index_generation()?,
        "index_digest": idx,
        "items_digest": items,
        "chunk_chars": ctx.config.storage.chunk_chars,
        "default_strategy": ctx.config.retrieval.strategy,
        "rrf_k": ctx.config.retrieval.rrf_k,
        "code_version": util::CODE_VERSION,
        "store_schema_version": crate::store::schema_version(),
    });
    let sid = format!("snap-{}", util::short_hash(format!("{digest}|{idx}|{items}|{generation}").as_bytes(), 12));
    if let Some(s) = get_snapshot(conn, &sid)? {
        return Ok(json!({"created": false, "snapshot": s}));
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        &format!("INSERT INTO snapshots({SNAP_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,'ready',?8)"),
        params![sid, util::now_ts(), cutoff, count, digest, generation, cfg.to_string(), note.map(|n| util::truncate_utf8(&util::sanitize_text(n), 300).to_string())],
    )?;
    crate::store::record_change(&tx, "snapshot_created", &sid, None, Some(&json!({"cutoff_rowid": cutoff, "corpus_digest": digest}).to_string()), "frozen corpus for replay", actor, None)?;
    tx.commit()?;
    Ok(json!({"created": true, "snapshot": get_snapshot(conn, &sid)?}))
}

pub fn snapshot_list(project: &Project) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    let mut st = db.conn.prepare(&format!("SELECT {SNAP_COLS} FROM snapshots ORDER BY created_at DESC, snapshot_id"))?;
    let v = st.query_map([], row_to_snapshot)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!(v))
}

/// Verify a snapshot is still replayable against the current store (fail closed).
pub fn verify_snapshot(conn: &Connection, id: &str) -> Result<Snapshot> {
    let Some(s) = get_snapshot(conn, id)? else {
        crate::bail_code!(Code::NotFound, "snapshot {id} not found");
    };
    if s.status != "ready" {
        crate::bail_code!(Code::Integrity, "snapshot {id} is {} ({}): replay unavailable; current data is never substituted", s.status, s.note.clone().unwrap_or_default());
    }
    let (digest, n) = corpus_digest(conn, s.cutoff_rowid)?;
    if digest != s.corpus_digest || n != s.record_count {
        crate::bail_code!(Code::Integrity, "snapshot {id}: frozen corpus changed (digest mismatch); replay unavailable");
    }
    let idx = index_digest(conn, s.cutoff_rowid)?;
    if s.config.get("index_digest").and_then(|v| v.as_str()) != Some(idx.as_str()) {
        crate::bail_code!(Code::Integrity, "snapshot {id}: event index changed since the snapshot (rebuild/chunking); create a new snapshot");
    }
    Ok(s)
}

pub fn snapshot_show(project: &Project, id: &str) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    let Some(s) = get_snapshot(&db.conn, id)? else {
        crate::bail_code!(Code::NotFound, "snapshot {id} not found");
    };
    let check = match verify_snapshot(&db.conn, id) {
        Ok(_) => json!({"replayable": true}),
        Err(e) => json!({"replayable": false, "reason": e.to_string()}),
    };
    Ok(json!({"snapshot": s, "verification": check}))
}

// ---------------------------------------------------------------- replay

#[derive(Debug, Clone)]
pub struct Returned {
    pub event_id: String,
    pub ts: Option<String>,
    pub rowid: i64,
    pub score: f64,
    #[allow(dead_code)] // diagnostics
    pub matched_by: Vec<String>,
    pub text: String,
}

/// Run the real ranking engine against the frozen corpus; first k distinct event IDs.
pub fn frozen_rank(conn: &Connection, text: &str, as_of: &str, cutoff: i64, strategy: Strategy, k: usize, rrf_k: f64) -> Result<Vec<Returned>> {
    let q = Query {
        text: text.to_string(),
        limit: k,
        since: None,
        until: Some(as_of.to_string()),
        kinds: Vec::new(),
        topic: None,
        strategy,
        as_of_rowid: Some(cutoff),
        generation: Some(NO_SUMMARIES.to_string()),
        include_internal: false,
        rrf_k,
    };
    let ranked = retrieval::rank(conn, &q, NO_SUMMARIES)?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for r in ranked {
        let Some(eid) = r.event_id.clone() else { continue };
        if !seen.insert(eid.clone()) {
            continue;
        }
        let (rowid, ets, text): (i64, Option<String>, String) =
            conn.query_row("SELECT e.id, e.ts, d.text FROM events e JOIN search_docs d ON d.id=?2 WHERE e.event_id=?1", params![eid, r.doc_rowid], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?;
        out.push(Returned { event_id: eid, ts: ets, rowid, score: r.score, matched_by: r.matched_by.clone(), text });
        if out.len() >= k {
            break;
        }
    }
    Ok(out)
}

/// Pure per-case retrieval scoring.
pub fn score_case(c: &dataset::Case, labels: &CaseLabels, returned: &[Returned], as_of: &str, cutoff: i64, k: usize) -> Map<String, Value> {
    let mut m = Map::new();
    let ids: Vec<&str> = returned.iter().map(|r| r.event_id.as_str()).collect();
    let future = returned.iter().filter(|r| r.rowid > cutoff || r.ts.as_deref().is_none_or(|t| t >= as_of)).count();
    let forbidden_records: Vec<&str> = ids.iter().copied().filter(|i| labels.forbidden.contains(*i)).collect();
    let forbidden_sub = returned.iter().filter(|r| c.forbidden_substrings.iter().any(|s| r.text.contains(s.as_str()))).count();
    let bytes: usize = returned.iter().map(|r| r.text.len()).sum();
    let tokens: u64 = returned.iter().map(|r| util::estimate_tokens(&r.text)).sum();
    m.insert("returned_ids".into(), json!(ids));
    m.insert("returned_count".into(), json!(ids.len()));
    m.insert("fewer_than_k".into(), json!(ids.len() < k));
    m.insert("zero_result".into(), json!(ids.is_empty()));
    m.insert("returned_bytes".into(), json!(bytes));
    m.insert("returned_tokens_est".into(), json!(tokens));
    m.insert("future_leaks".into(), json!(future));
    m.insert("forbidden_record_hits".into(), json!(forbidden_records));
    m.insert("forbidden_substring_hits".into(), json!(forbidden_sub));
    if c.answerable {
        let relevant: BTreeSet<&str> = labels.groups.iter().flatten().map(|s| s.as_str()).collect();
        let matched = labels.groups.iter().filter(|g| ids.iter().any(|i| g.contains(*i))).count();
        let first = ids.iter().position(|i| relevant.contains(i)).map(|p| p + 1);
        let rel_returned = ids.iter().filter(|i| relevant.contains(*i)).count();
        let ng = labels.groups.len().max(1) as f64;
        m.insert("hit".into(), json!(first.is_some()));
        m.insert("matched_groups".into(), json!(matched));
        m.insert("groups".into(), json!(labels.groups.len()));
        m.insert("recall".into(), json!(matched as f64 / ng));
        m.insert("all_required".into(), json!(matched == labels.groups.len()));
        m.insert("precision".into(), json!(rel_returned as f64 / k as f64));
        m.insert("first_relevant_rank".into(), json!(first));
        m.insert("rr".into(), json!(first.map(|r| 1.0 / r as f64).unwrap_or(0.0)));
    } else {
        m.insert("returned_any".into(), json!(!ids.is_empty()));
    }
    m
}

fn num(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64().or_else(|| x.as_bool().map(|b| if b { 1.0 } else { 0.0 })))
}

fn metric(sum: f64, n: usize) -> Value {
    if n == 0 { json!({"value": null, "denominator": 0}) } else { json!({"value": round6(sum / n as f64), "denominator": n}) }
}

pub fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// Pure aggregation of replay case results by scope (overall / split / task_type).
/// Unavailable and error cases are excluded from every denominator and counted separately.
pub fn aggregate(cases: &[Value]) -> Value {
    let mut scopes: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for c in cases {
        scopes.entry("overall".into()).or_default().push(c);
        if let Some(s) = c.get("split").and_then(|v| v.as_str()) {
            scopes.entry(format!("split:{s}")).or_default().push(c);
        }
        if let Some(t) = c.get("task_type").and_then(|v| v.as_str()) {
            scopes.entry(format!("task_type:{t}")).or_default().push(c);
        }
    }
    let mut out = Map::new();
    for (scope, v) in scopes {
        let ok: Vec<&Value> = v.iter().copied().filter(|c| c["status"] == "ok").collect();
        let ans: Vec<&Value> = ok.iter().copied().filter(|c| c["answerable"] == true).collect();
        let unans: Vec<&Value> = ok.iter().copied().filter(|c| c["answerable"] == false).collect();
        let crit: Vec<&Value> = ans.iter().copied().filter(|c| c["critical"] == true).collect();
        let s = |set: &[&Value], k: &str| set.iter().filter_map(|c| num(c, k)).sum::<f64>();
        let wsum: f64 = ans.iter().map(|c| num(c, "weight").unwrap_or(1.0)).sum();
        let wrec: f64 = ans.iter().map(|c| num(c, "weight").unwrap_or(1.0) * num(c, "recall").unwrap_or(0.0)).sum();
        let mut lat: Vec<f64> = ok.iter().filter_map(|c| num(c, "latency_ms")).collect();
        lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mut m = Map::new();
        m.insert("cases_total".into(), json!({"value": v.len(), "denominator": v.len()}));
        m.insert("cases_unavailable".into(), json!({"value": v.iter().filter(|c| c["status"] == "unavailable").count(), "denominator": v.len()}));
        m.insert("cases_error".into(), json!({"value": v.iter().filter(|c| c["status"] == "error").count(), "denominator": v.len()}));
        m.insert("hit_at_k".into(), metric(s(&ans, "hit"), ans.len()));
        m.insert("recall_at_k".into(), metric(s(&ans, "recall"), ans.len()));
        m.insert("weighted_recall_at_k".into(), if ans.is_empty() { json!({"value": null, "denominator": 0}) } else { json!({"value": round6(wrec / wsum), "denominator": ans.len()}) });
        m.insert("all_required_at_k".into(), metric(s(&ans, "all_required"), ans.len()));
        m.insert("precision_at_k".into(), metric(s(&ans, "precision"), ans.len()));
        m.insert("mrr_at_k".into(), metric(s(&ans, "rr"), ans.len()));
        m.insert("critical_hit_at_k".into(), metric(s(&crit, "hit"), crit.len()));
        m.insert("unanswerable_returned_any_rate".into(), metric(s(&unans, "returned_any"), unans.len()));
        m.insert("zero_result_rate".into(), metric(s(&ok, "zero_result"), ok.len()));
        m.insert("fewer_than_k_rate".into(), metric(s(&ok, "fewer_than_k"), ok.len()));
        m.insert("mean_returned_bytes".into(), metric(s(&ok, "returned_bytes"), ok.len()));
        m.insert("mean_returned_tokens_est".into(), metric(s(&ok, "returned_tokens_est"), ok.len()));
        m.insert("future_leaks".into(), json!({"value": s(&ok, "future_leaks"), "denominator": ok.len()}));
        m.insert("forbidden_hits".into(), json!({"value": ok.iter().map(|c| c["forbidden_record_hits"].as_array().map(|a| a.len()).unwrap_or(0) as f64 + num(c, "forbidden_substring_hits").unwrap_or(0.0)).sum::<f64>(), "denominator": ok.len()}));
        m.insert("latency_p50_ms".into(), json!({"value": util::percentile(&lat, 50.0).map(round6), "denominator": lat.len(), "deterministic": false}));
        m.insert("latency_p95_ms".into(), json!({"value": util::percentile(&lat, 95.0).map(round6), "denominator": lat.len(), "deterministic": false}));
        out.insert(scope, Value::Object(m));
    }
    Value::Object(out)
}

// ---------------------------------------------------------------- run output

pub const RUN_FILES: &[&str] = &["run_manifest.json", "case_results.jsonl", "metrics.json", "report.md"];

/// Write run files into a private staging dir, then atomically move into place.
/// An existing non-empty output is replaced only with --force and only if it is a CCMEM run.
pub fn publish_run(out: &Path, files: &[(&str, Vec<u8>)], force: bool) -> Result<BTreeMap<String, Value>> {
    let out = util::absolutize(out)?;
    if out.exists() {
        let meta = std::fs::symlink_metadata(&out)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            crate::bail_code!(Code::Conflict, "--out {} exists and is not a directory", out.display());
        }
        let nonempty = std::fs::read_dir(&out)?.next().is_some();
        if nonempty {
            if !force || !(out.join("run_manifest.json").exists() || out.join("compare.json").exists()) {
                crate::bail_code!(Code::Conflict, "--out {} is not empty (use --force to replace a previous CCMEM run directory)", out.display());
            }
            for f in RUN_FILES.iter().chain(["compare.json", "compare.md"].iter()) {
                let p = out.join(f);
                if p.exists() {
                    std::fs::remove_file(p)?;
                }
            }
        }
        std::fs::remove_dir(&out).map_err(|e| crate::error::app_err(Code::Conflict, format!("--out {} contains other files; refusing to replace ({e})", out.display())))?;
    }
    let parent = out.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)?;
    let staging = parent.join(format!(".{}.staging-{}", out.file_name().and_then(|s| s.to_str()).unwrap_or("run"), util::short_hash(util::new_id("s").as_bytes(), 8)));
    util::create_private_dir(&staging)?;
    let mut index = BTreeMap::new();
    let res = (|| -> Result<()> {
        for (name, bytes) in files {
            util::write_private_atomic(&staging.join(name), bytes)?;
            index.insert(name.to_string(), json!({"bytes": bytes.len(), "blake3": util::hash_hex(bytes)}));
        }
        util::failpoint("run_before_publish");
        std::fs::rename(&staging, &out)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    Ok(index)
}

pub fn jsonl(rows: &[Value]) -> Vec<u8> {
    let mut s = String::new();
    for r in rows {
        s.push_str(&r.to_string());
        s.push('\n');
    }
    s.into_bytes()
}

pub fn pretty(v: &Value) -> Vec<u8> {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_default();
    s.push('\n');
    s.into_bytes()
}

pub fn build_kind() -> &'static str {
    if cfg!(debug_assertions) { "debug" } else { "release" }
}

pub fn sqlite_version() -> String {
    rusqlite::version().to_string()
}

/// Record a finished run (metadata only) in eval_runs/eval_cases/eval_results.
#[allow(clippy::too_many_arguments)]
pub fn record_run(
    project: &Project,
    run_id: &str,
    kind: &str,
    ds: Option<&Dataset>,
    snapshot: Option<&str>,
    strategy: Option<&str>,
    mode: Option<&str>,
    k: Option<usize>,
    metrics: &Value,
    manifest: &Value,
    cases: &[Value],
    status: &str,
) -> Result<()> {
    let mut db = ProjectDb::open(project, 5000)?;
    let tx = db.conn.transaction()?;
    tx.execute(
        "INSERT INTO eval_runs(run_id, kind, created_at, dataset_digest, dataset_id, snapshot_id, strategy, mode, k, metrics, manifest, status) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            run_id,
            kind,
            util::now_ts(),
            ds.map(|d| d.digest.clone()),
            ds.map(|d| d.dataset_id.clone()),
            snapshot,
            strategy,
            mode,
            k.map(|k| k as i64),
            metrics.to_string(),
            manifest.to_string(),
            status
        ],
    )?;
    for c in cases {
        let mut slim = c.clone();
        if let Some(o) = slim.as_object_mut() {
            o.remove("answer");
        }
        tx.execute(
            "INSERT INTO eval_cases(run_id, case_id, split, task_type, result) VALUES (?1,?2,?3,?4,?5)",
            params![run_id, c["case_id"].as_str().unwrap_or(""), c["split"].as_str(), c["task_type"].as_str(), slim.to_string()],
        )?;
    }
    if let Some(obj) = metrics.as_object() {
        for (scope, ms) in obj {
            if let Some(ms) = ms.as_object() {
                for (name, mv) in ms {
                    tx.execute(
                        "INSERT INTO eval_results(run_id, scope, metric, value, denominator) VALUES (?1,?2,?3,?4,?5)",
                        params![run_id, scope, name, mv.get("value").and_then(|v| v.as_f64()), mv.get("denominator").and_then(|v| v.as_i64())],
                    )?;
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

pub struct ReplayArgs {
    pub dataset: PathBuf,
    pub snapshot: String,
    pub strategy: String,
    pub k: usize,
    pub repeat: usize,
    pub out: PathBuf,
    pub force: bool,
}

/// Load dataset, verify snapshot, resolve labels. Shared by replay and evaluate.
pub fn prepare(conn: &Connection, dataset_path: &Path, snapshot: &str) -> Result<(Dataset, crate::replay::Snapshot, Vec<CaseLabels>)> {
    let ds = dataset::load(dataset_path)?;
    if ds.digest_mismatch {
        crate::bail_code!(Code::Integrity, "dataset {} does not match its sealed manifest digest", ds.dataset_id);
    }
    let snap = verify_snapshot(conn, snapshot)?;
    let v = dataset::validate(Some((conn, snap.cutoff_rowid, "snapshot")), &ds)?;
    let n = v["problems"].as_array().map(|a| a.len()).unwrap_or(0);
    if n > 0 {
        crate::bail_code!(Code::Usage, "dataset has {n} validation problems against snapshot {snapshot}; run `ccmem dataset validate --dataset {} --snapshot {snapshot}`", dataset_path.display());
    }
    let mut labels = Vec::new();
    for c in &ds.cases {
        labels.push(dataset::resolve_case(conn, c, snap.cutoff_rowid)?);
    }
    Ok((ds, snap, labels))
}

pub const REPLAY_LIMITATIONS: &[&str] = &[
    "Fixed-query replay: does not simulate an agent reformulating queries or choosing reads.",
    "Derived summaries and L0 items are excluded from replay ranking (they may postdate as_of); event documents only.",
    "Latency is wall-clock on this machine (non-deterministic); rankings and relevance metrics are deterministic.",
    "Precision@k uses a fixed k denominator; cases with fewer than k results are reported separately.",
    "Synthetic fixture metrics are descriptive only and say nothing about production quality.",
];

pub fn replay(ctx: &Ctx, project: &Project, a: &ReplayArgs) -> Result<Value> {
    if a.k == 0 || a.k > 50 {
        crate::bail_code!(Code::Usage, "--k must be between 1 and 50");
    }
    if a.repeat == 0 || a.repeat > 20 {
        crate::bail_code!(Code::Usage, "--repeat must be between 1 and 20");
    }
    let strategy = Strategy::parse(&a.strategy)?;
    let started = Instant::now();
    let run_id = util::new_id("run");
    let db = ProjectDb::open_read_only(project)?;
    let conn = &db.conn;
    let (ds, snap, labels) = prepare(conn, &a.dataset, &a.snapshot)?;
    let rrf_k = snap.config.get("rrf_k").and_then(|v| v.as_f64()).unwrap_or(ctx.config.retrieval.rrf_k);
    let mut rows = Vec::new();
    let mut rank_h = blake3::Hasher::new();
    for (c, lab) in ds.cases.iter().zip(labels.iter()) {
        let as_of = util::ts(util::parse_time(&c.as_of)?);
        let mut row = Map::new();
        row.insert("case_id".into(), json!(c.case_id));
        row.insert("split".into(), json!(c.split));
        row.insert("task_type".into(), json!(c.task_type));
        row.insert("answerable".into(), json!(c.answerable));
        row.insert("critical".into(), json!(c.critical));
        row.insert("weight".into(), json!(c.weight));
        row.insert("as_of".into(), json!(as_of));
        row.insert("query_hash".into(), json!(util::short_hash(c.query.as_bytes(), 16)));
        if lab.unavailable {
            row.insert("status".into(), json!("unavailable"));
            row.insert("reason".into(), json!("labeled evidence not in frozen corpus"));
            rows.push(Value::Object(row));
            continue;
        }
        let mut lat = Vec::new();
        let mut result = None;
        for _ in 0..a.repeat {
            let t = Instant::now();
            let r = frozen_rank(conn, &c.query, &as_of, snap.cutoff_rowid, strategy, a.k, rrf_k);
            lat.push(t.elapsed().as_secs_f64() * 1000.0);
            if result.is_none() {
                result = Some(r);
            }
        }
        lat.sort_by(|x, y| x.partial_cmp(y).unwrap());
        match result.unwrap() {
            Err(e) => {
                row.insert("status".into(), json!("error"));
                row.insert("error".into(), json!(util::truncate_utf8(&e.to_string(), 200)));
            }
            Ok(ret) => {
                row.insert("status".into(), json!("ok"));
                rank_h.update(format!("{}:{}\n", c.case_id, ret.iter().map(|r| r.event_id.as_str()).collect::<Vec<_>>().join(",")).as_bytes());
                row.extend(score_case(c, lab, &ret, &as_of, snap.cutoff_rowid, a.k));
                row.insert("scores".into(), json!(ret.iter().map(|r| round6(r.score)).collect::<Vec<_>>()));
                row.insert("latency_ms".into(), json!(round6(util::percentile(&lat, 50.0).unwrap_or(0.0))));
                row.insert("latency_samples".into(), json!(lat.len()));
            }
        }
        rows.push(Value::Object(row));
    }
    let metrics = aggregate(&rows);
    let ranking_digest = rank_h.finalize().to_hex().to_string();
    let mut manifest = json!({
        "schema_version": RUN_SCHEMA_VERSION,
        "run_id": run_id,
        "kind": "replay",
        "created_at": util::now_ts(),
        "code_version": util::CODE_VERSION,
        "dataset": {"dataset_id": ds.dataset_id, "digest": ds.digest, "case_count": ds.cases.len(), "manifest_present": ds.manifest.is_some()},
        "snapshot": {"snapshot_id": snap.snapshot_id, "cutoff_rowid": snap.cutoff_rowid, "corpus_digest": snap.corpus_digest, "record_count": snap.record_count, "index_digest": snap.config.get("index_digest"), "index_generation": snap.config.get("index_generation")},
        "strategy": strategy.name(),
        "k": a.k,
        "repeat": a.repeat,
        "rrf_k": rrf_k,
        "case_order": "case_id ascending",
        "filters": {"until": "case as_of (exclusive)", "as_of_rowid": snap.cutoff_rowid, "summaries": "excluded", "internal_events": "excluded"},
        "ranking_digest": ranking_digest,
        "model_calls": 0,
        "network": false,
        "mutation": "read-only store connection; only run metadata is recorded in eval_runs",
        "environment": {"platform": util::platform(), "sqlite": sqlite_version(), "build": build_kind(), "source_digest": env!("CCMEM_SOURCE_DIGEST"), "latency_condition": "warm process, single machine"},
        "limitations": REPLAY_LIMITATIONS,
        "elapsed_ms": round6(started.elapsed().as_secs_f64() * 1000.0),
    });
    let report = replay_report(&manifest, &metrics, &rows);
    let files_list: Vec<(&str, Vec<u8>)> =
        vec![("case_results.jsonl", jsonl(&rows)), ("metrics.json", pretty(&json!({"schema_version": RUN_SCHEMA_VERSION, "run_id": run_id, "metrics": metrics}))), ("report.md", report.into_bytes())];
    // Manifest lists the other files' digests (never its own).
    let mut idx = BTreeMap::new();
    for (n, b) in &files_list {
        idx.insert(n.to_string(), json!({"bytes": b.len(), "blake3": util::hash_hex(b)}));
    }
    manifest["files"] = json!(idx);
    let mut all = files_list;
    all.push(("run_manifest.json", pretty(&manifest)));
    drop(db);
    publish_run(&a.out, &all, a.force)?;
    record_run(project, &run_id, "replay", Some(&ds), Some(&snap.snapshot_id), Some(strategy.name()), None, Some(a.k), &metrics, &manifest, &rows, "completed")?;
    Ok(
        json!({"run_id": run_id, "out": util::absolutize(&a.out)?.display().to_string(), "strategy": strategy.name(), "k": a.k, "ranking_digest": ranking_digest, "model_calls": 0, "overall": metrics["overall"]}),
    )
}

fn fmt_metric(m: &Value) -> String {
    match m.get("value") {
        Some(Value::Null) | None => format!("n/a (n={})", m.get("denominator").and_then(|d| d.as_i64()).unwrap_or(0)),
        Some(v) => format!("{} (n={})", v.as_f64().map(|f| format!("{f:.3}")).unwrap_or_else(|| v.to_string()), m.get("denominator").and_then(|d| d.as_i64()).unwrap_or(0)),
    }
}

fn replay_report(manifest: &Value, metrics: &Value, rows: &[Value]) -> String {
    let mut s = String::new();
    s.push_str(&format!("# CCMEM replay {}\n\n", manifest["run_id"].as_str().unwrap_or("")));
    s.push_str(&format!(
        "- dataset: `{}` (digest {})\n- snapshot: `{}` cutoff_rowid={}\n- strategy: `{}`  k={}\n- model calls: 0, network: none\n\n",
        manifest["dataset"]["dataset_id"].as_str().unwrap_or(""),
        &manifest["dataset"]["digest"].as_str().unwrap_or("")[..12.min(manifest["dataset"]["digest"].as_str().unwrap_or("").len())],
        manifest["snapshot"]["snapshot_id"].as_str().unwrap_or(""),
        manifest["snapshot"]["cutoff_rowid"],
        manifest["strategy"].as_str().unwrap_or(""),
        manifest["k"]
    ));
    s.push_str("## Overall metrics (descriptive; synthetic fixture)\n\n| metric | value |\n|---|---|\n");
    if let Some(o) = metrics["overall"].as_object() {
        for (k, v) in o {
            s.push_str(&format!("| {k} | {} |\n", fmt_metric(v)));
        }
    }
    s.push_str("\n## By split\n\n| scope | hit@k | recall@k | mrr@k |\n|---|---|---|---|\n");
    if let Some(o) = metrics.as_object() {
        for (scope, m) in o.iter().filter(|(k, _)| k.starts_with("split:") || k.starts_with("task_type:")) {
            s.push_str(&format!("| {scope} | {} | {} | {} |\n", fmt_metric(&m["hit_at_k"]), fmt_metric(&m["recall_at_k"]), fmt_metric(&m["mrr_at_k"])));
        }
    }
    s.push_str("\n## Cases (query text omitted; see dataset)\n\n| case | split | status | hit | recall | rr | returned |\n|---|---|---|---|---|---|---|\n");
    for r in rows {
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            r["case_id"].as_str().unwrap_or(""),
            r["split"].as_str().unwrap_or(""),
            r["status"].as_str().unwrap_or(""),
            r.get("hit").map(|v| v.to_string()).unwrap_or("-".into()),
            r.get("recall").and_then(|v| v.as_f64()).map(|f| format!("{f:.2}")).unwrap_or("-".into()),
            r.get("rr").and_then(|v| v.as_f64()).map(|f| format!("{f:.2}")).unwrap_or("-".into()),
            r.get("returned_count").map(|v| v.to_string()).unwrap_or("-".into()),
        ));
    }
    s.push_str("\n## Limitations\n\n");
    for l in REPLAY_LIMITATIONS {
        s.push_str(&format!("- {l}\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_hand_computed() {
        // 2 answerable ok cases, 1 unanswerable ok, 1 unavailable, 1 error.
        let rows = vec![
            json!({"case_id":"a","split":"dev","task_type":"x","status":"ok","answerable":true,"critical":true,"weight":1.0,"hit":true,"recall":0.5,"all_required":false,"precision":0.2,"rr":0.5,"zero_result":false,"fewer_than_k":false,"returned_bytes":100,"returned_tokens_est":25,"future_leaks":0,"forbidden_record_hits":[],"forbidden_substring_hits":0,"latency_ms":2.0}),
            json!({"case_id":"b","split":"held_out","task_type":"x","status":"ok","answerable":true,"critical":false,"weight":3.0,"hit":false,"recall":0.0,"all_required":false,"precision":0.0,"rr":0.0,"zero_result":true,"fewer_than_k":true,"returned_bytes":0,"returned_tokens_est":0,"future_leaks":0,"forbidden_record_hits":[],"forbidden_substring_hits":0,"latency_ms":4.0}),
            json!({"case_id":"c","split":"dev","task_type":"y","status":"ok","answerable":false,"critical":false,"weight":1.0,"returned_any":true,"zero_result":false,"fewer_than_k":false,"returned_bytes":50,"returned_tokens_est":12,"future_leaks":0,"forbidden_record_hits":["evt-1"],"forbidden_substring_hits":1,"latency_ms":6.0}),
            json!({"case_id":"d","split":"dev","task_type":"x","status":"unavailable","answerable":true,"critical":true}),
            json!({"case_id":"e","split":"dev","task_type":"x","status":"error","answerable":true,"critical":false}),
        ];
        let m = aggregate(&rows);
        let o = &m["overall"];
        assert_eq!(o["cases_total"]["value"], 5);
        assert_eq!(o["cases_unavailable"]["value"], 1);
        assert_eq!(o["cases_error"]["value"], 1);
        assert_eq!(o["hit_at_k"]["value"], 0.5);
        assert_eq!(o["hit_at_k"]["denominator"], 2);
        assert_eq!(o["recall_at_k"]["value"], 0.25);
        // weighted: (1*0.5 + 3*0)/4
        assert_eq!(o["weighted_recall_at_k"]["value"], 0.125);
        assert_eq!(o["precision_at_k"]["value"], 0.1);
        assert_eq!(o["mrr_at_k"]["value"], 0.25);
        assert_eq!(o["all_required_at_k"]["value"], 0.0);
        assert_eq!(o["critical_hit_at_k"]["value"], 1.0);
        assert_eq!(o["critical_hit_at_k"]["denominator"], 1);
        assert_eq!(o["unanswerable_returned_any_rate"]["value"], 1.0);
        assert_eq!(o["unanswerable_returned_any_rate"]["denominator"], 1);
        assert_eq!(o["zero_result_rate"]["denominator"], 3);
        assert_eq!(o["mean_returned_bytes"]["value"], 50.0);
        assert_eq!(o["forbidden_hits"]["value"], 2.0);
        assert_eq!(o["latency_p50_ms"]["value"], 4.0);
        // empty scope → null, not zero
        assert_eq!(m["split:held_out"]["mrr_at_k"]["value"], 0.0);
        assert!(m["task_type:y"]["hit_at_k"]["value"].is_null());
        assert_eq!(m["task_type:y"]["hit_at_k"]["denominator"], 0);
    }
}
