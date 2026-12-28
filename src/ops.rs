//! Operational commands: status, doctor, verify (quick/full), maintenance.

use crate::app::Ctx;
use crate::collector::{self, SyncOpts};
use crate::hooks;
use crate::index;
use crate::lock;
use crate::registry::{Project, Registry};
use crate::scheduler;
use crate::store::{self, ProjectDb};
use crate::util;
use anyhow::Result;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::time::Duration;

pub fn status(ctx: &Ctx, project: &Project) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    let q = |sql: &str| -> i64 { db.conn.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
    let last_sync: Option<(String, String, String)> =
        db.conn.query_row("SELECT started_at, trigger, freshness FROM sync_runs ORDER BY started_at DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    let mut pending_bytes = 0u64;
    let mut missing = 0;
    {
        let mut st = db.conn.prepare("SELECT path, committed_offset FROM sources")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (p, off) = r?;
            match std::fs::metadata(&p) {
                Ok(m) => pending_bytes += m.len().saturating_sub(off as u64),
                Err(_) => missing += 1,
            }
        }
    }
    let mut states = serde_json::Map::new();
    {
        let mut st = db.conn.prepare("SELECT coverage_state, count(*) FROM sources GROUP BY coverage_state")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, v) = r?;
            states.insert(k, json!(v));
        }
    }
    let dirty = std::fs::read_dir(db.dirty_dir()).map(|d| d.count()).unwrap_or(0);
    Ok(json!({
        "project": {"alias": project.alias, "name": project.name, "project_id": project.project_id, "state": project.state, "enrolled_at": project.enrolled_at, "retention_days": project.retention_days},
        "sessions": q("SELECT count(*) FROM sessions"),
        "sources": q("SELECT count(*) FROM sources"),
        "source_states": states,
        "raw_records": q("SELECT count(*) FROM raw_records"),
        "events": q("SELECT count(*) FROM events"),
        "search_docs": q("SELECT count(*) FROM search_docs"),
        "malformed_records": q("SELECT count(*) FROM raw_records WHERE parse_state IN ('malformed','invalid_utf8')"),
        "open_gaps": q("SELECT count(*) FROM source_gaps WHERE resolved=0"),
        "pre_enrollment_gaps": q("SELECT count(*) FROM source_gaps WHERE resolved=0 AND kind='pre_enrollment'"),
        "pending_bytes_estimate": pending_bytes,
        "missing_sources": missing,
        "dirty_markers": dirty,
        "index_pending": q("SELECT count(*) FROM index_pending WHERE state='pending'"),
        "memory_items_active_generation": db.conn.query_row("SELECT count(*) FROM memory_items WHERE generation_id=(SELECT value FROM project_meta WHERE key='active_generation')", [], |r| r.get::<_, i64>(0)).unwrap_or(0),
        "active_generation": db.active_generation()?,
        "index_generation": db.index_generation()?,
        "last_sync": last_sync.map(|(a, b, c)| json!({"at": a, "trigger": b, "freshness": c})),
        "storage_bytes": db.storage_bytes(),
        "jobs_pending": q("SELECT count(*) FROM jobs WHERE state IN ('queued','leased','retry_wait')"),
        "model_automation_enabled": ctx.config.budget.automation_enabled && ctx.config.encoding.enabled,
    }))
}

fn check(name: &str, level: &str, detail: impl Into<Value>) -> Value {
    json!({"check": name, "level": level, "detail": detail.into()})
}

pub fn doctor(ctx: &Ctx) -> Result<Value> {
    let mut checks = Vec::new();
    let bin = hooks::binary_path().map(|p| p.display().to_string()).unwrap_or_default();
    checks.push(check("executable", "ok", bin));
    checks.push(check("build", "ok", crate::util::build_info()));
    match hooks::detect_claude(ctx) {
        Ok((path, v)) => {
            let interrupt = hooks::parse_version(&v).is_some_and(|x| x >= hooks::MIN_INTERRUPT_VERSION);
            checks.push(check("claude_version", "ok", json!({"version": v, "path": path.display().to_string(), "interrupt_hook_supported": interrupt})))
        }
        Err(why) => checks.push(check("claude_version", "warning", format!("claude CLI version not verified ({why}); hooks can still be installed manually"))),
    }
    // SQLite capabilities
    let mem = rusqlite::Connection::open_in_memory()?;
    let ver: String = mem.query_row("SELECT sqlite_version()", [], |r| r.get(0))?;
    let fts5 = mem.execute_batch("CREATE VIRTUAL TABLE t USING fts5(x)").is_ok();
    let tri = mem.execute_batch("CREATE VIRTUAL TABLE t2 USING fts5(x, tokenize='trigram')").is_ok();
    checks.push(check("sqlite", if fts5 && tri { "ok" } else { "error" }, json!({"version": ver, "fts5": fts5, "trigram": tri})));
    // Root & permissions
    let root_perm = if ctx.root.exists() { if util::is_permissive(&ctx.root) { "warning" } else { "ok" } } else { "info" };
    checks.push(check("root", root_perm, json!({"path": ctx.root, "exists": ctx.root.exists(), "permissive": ctx.root.exists() && util::is_permissive(&ctx.root)})));
    checks.push(check("config", "ok", json!({"path": ctx.config_path, "exists": ctx.config_path.exists(), "hash": ctx.config.hash()})));
    let claude_dirs = ctx.config.claude_dirs().unwrap_or_default();
    checks.push(check("claude_transcript_roots", "ok", json!(claude_dirs.iter().map(|d| json!({"path": d, "projects_dir_exists": d.join("projects").is_dir()})).collect::<Vec<_>>())));
    // Projects
    let reg = Registry::open(ctx, false)?;
    let projects = reg.list()?;
    let cwd_proj = std::env::current_dir().ok().and_then(|c| reg.resolve_path(&c).ok().flatten()).map(|p| p.alias);
    let mut plist = Vec::new();
    for p in &projects {
        let health = match ProjectDb::open_read_only(p) {
            Ok(db) => {
                let qc: String = db.conn.query_row("PRAGMA quick_check", [], |r| r.get(0)).unwrap_or_else(|e| e.to_string());
                let sv: i64 = db.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap_or(-1);
                json!({"quick_check": qc, "schema_version": sv, "expected_schema": store::schema_version(), "store_permissive": util::is_permissive(&p.store)})
            }
            Err(e) => json!({"error": format!("{}", crate::error::code_of(&e).exit_code())}),
        };
        plist.push(json!({"alias": p.alias, "name": p.name, "state": p.state, "retention_days": p.retention_days, "db": health}));
    }
    checks.push(check("projects", if projects.is_empty() { "info" } else { "ok" }, json!({"count": projects.len(), "cwd_project": cwd_proj, "projects": plist})));
    checks.push(check("quarantine", if reg.quarantine_count()? > 0 { "warning" } else { "ok" }, reg.quarantine_count()?));
    checks.push(check("hooks", "info", hooks::status(ctx).unwrap_or(json!({"error": "unavailable"}))));
    checks.push(check("scheduler", "info", scheduler::status(ctx).unwrap_or(json!({"error": "unavailable"}))));
    checks.push(check("dashboard_assets", "ok", json!({"embedded": crate::assets::KIND, "files": crate::assets::count()})));
    let prov = &ctx.config.provider;
    checks.push(check(
        "provider",
        if prov.kind == "claude_cli" && !prov.route_approved { "warning" } else { "ok" },
        json!({"kind": prov.kind, "route_approved": prov.route_approved, "allowed_models": prov.allowed_models, "encoding_enabled": ctx.config.encoding.enabled}),
    ));
    let budget = crate::budget::status(ctx).unwrap_or(json!({"error": "unavailable"}));
    checks.push(check("budget", "info", budget));
    let errors = checks.iter().filter(|c| c["level"] == "error").count();
    let warnings = checks.iter().filter(|c| c["level"] == "warning").count();
    Ok(json!({"ok": errors == 0, "errors": errors, "warnings": warnings, "checks": checks}))
}

pub fn verify(project: &Project, full: bool) -> Result<Value> {
    let db = ProjectDb::open_read_only(project)?;
    let qc: String = db.conn.query_row(if full { "PRAGMA integrity_check" } else { "PRAGMA quick_check" }, [], |r| r.get(0))?;
    let fk: i64 = db.conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))?;
    let q = |sql: &str| -> i64 { db.conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1) };
    let orphan_events = q("SELECT count(*) FROM events e WHERE e.raw_record_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM raw_records r WHERE r.record_id=e.raw_record_id)");
    let orphan_evidence = q("SELECT count(*) FROM evidence_links l WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.event_id=l.event_id)");
    let orphan_docs = q("SELECT count(*) FROM search_docs d WHERE d.event_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM events e WHERE e.event_id=d.event_id)");
    let pending = q("SELECT count(*) FROM index_pending WHERE state='pending'");
    let mut by_state = serde_json::Map::new();
    let mut source_reports = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    {
        let mut st = db.conn.prepare("SELECT source_id, path, generation, committed_offset, coverage_state, prefix_fp, tail_fp FROM sources")?;
        let rows: Vec<(String, String, i64, i64, String, Option<String>, Option<String>)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?.collect::<rusqlite::Result<_>>()?;
        for (sid, path, generation, committed, state, _pfp, _tfp) in rows {
            // Contiguity of captured ranges for the current generation (plus pre-enrollment gaps).
            let mut ranges: Vec<(i64, i64, &str)> = Vec::new();
            let mut st2 = db.conn.prepare("SELECT byte_start, byte_end FROM raw_records WHERE source_id=?1 AND generation=?2 ORDER BY byte_start")?;
            let rr: Vec<(i64, i64)> = st2.query_map(rusqlite::params![sid, generation], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            for (a, b) in &rr {
                ranges.push((*a, *b, "captured"));
            }
            let mut st3 = db.conn.prepare("SELECT byte_start, coalesce(byte_end, byte_start), kind FROM source_gaps WHERE source_id=?1 AND generation=?2 AND resolved=0")?;
            let gaps: Vec<(i64, i64, String)> = st3.query_map(rusqlite::params![sid, generation], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            for (a, b, _) in &gaps {
                ranges.push((*a, *b, "gap"));
            }
            ranges.sort();
            let mut cursor = 0i64;
            let mut holes = 0;
            for (a, b, _) in &ranges {
                if *a > cursor {
                    holes += 1;
                }
                cursor = cursor.max(*b);
            }
            if cursor < committed {
                holes += 1;
            }
            if cursor > committed {
                problems.push(format!("{sid}: captured bytes beyond checkpoint"));
            }
            let mut report = json!({"source_id": sid, "generation": generation, "committed_offset": committed, "coverage_state": state, "records": rr.len(), "unexplained_holes": holes, "gaps": gaps.iter().map(|g| json!({"start": g.0, "end": g.1, "kind": g.2})).collect::<Vec<_>>()});
            let availability;
            match std::fs::read(&path) {
                Err(_) => availability = "source_unavailable_unknown",
                Ok(bytes) => {
                    if (bytes.len() as i64) < committed {
                        availability = "source_diverged_truncated";
                    } else if full {
                        let mut mismatched = 0;
                        let mut st4 = db.conn.prepare("SELECT byte_start, byte_end, hash FROM raw_records WHERE source_id=?1 AND generation=?2")?;
                        for r in st4.query_map(rusqlite::params![sid, generation], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))? {
                            let (a, b, h) = r?;
                            if util::hash_hex(&bytes[a as usize..b as usize]) != h {
                                mismatched += 1;
                            }
                        }
                        report["hash_mismatches_vs_source"] = json!(mismatched);
                        availability = if mismatched > 0 { "source_diverged_content" } else { "verified_against_source" };
                    } else {
                        availability = "present_not_rehashed";
                    }
                }
            }
            report["availability"] = json!(availability);
            *by_state.entry(availability.to_string()).or_insert(json!(0)) = json!(by_state.get(availability).and_then(|v| v.as_i64()).unwrap_or(0) + 1);
            if holes > 0 {
                problems.push(format!("{sid}: {holes} unexplained hole(s) in captured ranges"));
            }
            source_reports.push(report);
        }
    }
    let mut stored_hash_mismatch = 0;
    let mut fts_problems = Vec::new();
    if full {
        let mut st = db.conn.prepare("SELECT raw_bytes, hash FROM raw_records")?;
        for r in st.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, String>(1)?)))? {
            let (b, h) = r?;
            if util::hash_hex(&b) != h {
                stored_hash_mismatch += 1;
            }
        }
        // FTS checks need a writable connection for the integrity-check command.
        let rw = ProjectDb::open(project, 2000)?;
        fts_problems = index::check(&rw.conn)?;
        let docs: i64 = rw.conn.query_row("SELECT count(*) FROM search_docs", [], |r| r.get(0))?;
        let fts: i64 = rw.conn.query_row("SELECT count(*) FROM docs_fts", [], |r| r.get(0))?;
        if docs != fts {
            fts_problems.push(format!("docs_fts rows {fts} != search_docs {docs}"));
        }
        let gens: i64 = rw.conn.query_row("SELECT count(*) FROM memory_items m WHERE NOT EXISTS (SELECT 1 FROM derived_generations g WHERE g.generation_id=m.generation_id)", [], |r| r.get(0))?;
        if gens > 0 {
            fts_problems.push(format!("{gens} memory items reference missing generations"));
        }
    }
    let records: i64 = q("SELECT count(*) FROM raw_records");
    let malformed: i64 = q("SELECT count(*) FROM raw_records WHERE parse_state IN ('malformed','invalid_utf8')");
    let ok = qc == "ok" && fk == 0 && orphan_events == 0 && orphan_evidence == 0 && orphan_docs == 0 && stored_hash_mismatch == 0 && fts_problems.is_empty() && problems.is_empty();
    Ok(json!({
        "ok": ok,
        "mode": if full { "full" } else { "quick" },
        "sqlite_check": qc,
        "foreign_key_violations": fk,
        "orphans": {"events": orphan_events, "evidence_links": orphan_evidence, "search_docs": orphan_docs},
        "index_pending": pending,
        "records": {"captured": records, "malformed_or_invalid_utf8": malformed},
        "stored_hash_mismatches": if full { json!(stored_hash_mismatch) } else { json!(null) },
        "fts_and_derived_problems": fts_problems,
        "sources_by_availability": by_state,
        "problems": problems,
        "sources": source_reports,
        "note": "Coverage is reported per known source; a missing source file is 'unknown', not proof of loss or completeness."
    }))
}

/// Internal `maintenance` (launchd): global single-run lock, bounded sync of all enabled
/// projects with discovery, bounded housekeeping, and job eligibility only when enabled.
pub fn maintenance(ctx: &Ctx) -> Result<Value> {
    ctx.ensure_root()?;
    let Some(_lock) = lock::try_lock(&ctx.root.join("maintenance.lock"), Duration::from_millis(0))? else {
        return Ok(json!({"skipped": "another maintenance run holds the lock"}));
    };
    let reg = Registry::open(ctx, false)?;
    let budget = Duration::from_millis(ctx.config.scheduler.maintenance_time_budget_ms);
    let started = std::time::Instant::now();
    let mut runs = Vec::new();
    for p in reg.list()?.into_iter().filter(|p| p.enabled()) {
        let remaining = budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            runs.push(json!({"project": p.alias, "skipped": "time_budget"}));
            continue;
        }
        let r = collector::sync_project(ctx, &reg, &p, &SyncOpts { trigger: "scheduler", budget: Some(remaining), discover: true, scoped_discovery: false, dry_run: false });
        let mut v = match r {
            Ok(r) => serde_json::to_value(r)?,
            Err(e) => json!({"project": p.alias, "error_class": collector::classify_error(&e)}),
        };
        if let Ok(h) = housekeeping(ctx, &p) {
            v["housekeeping"] = h;
        }
        if ctx.config.encoding.enabled && ctx.config.budget.automation_enabled {
            v["jobs"] = crate::jobs::maintenance_tick(ctx, &p).unwrap_or_else(|e| json!({"error_class": collector::classify_error(&e), "code": crate::error::code_of(&e).exit_code()}));
        } else {
            v["jobs"] = json!("model automation disabled (default)");
        }
        runs.push(v);
    }
    let ru = util::rusage_self();
    Ok(json!({"runs": runs, "wall_ms": started.elapsed().as_secs_f64() * 1000.0, "rusage": ru}))
}

/// Bounded housekeeping: prune old telemetry beyond telemetry_retention_days and report
/// (never auto-delete) raw data older than the project retention unless explicitly enabled.
pub fn housekeeping(ctx: &Ctx, p: &Project) -> Result<Value> {
    let db = ProjectDb::open(p, 2000)?;
    let cutoff = util::ts(util::now() - chrono::Duration::days(ctx.config.storage.telemetry_retention_days as i64));
    let pruned = db.conn.execute("DELETE FROM resource_samples WHERE ts < ?1", [&cutoff]).unwrap_or(0);
    let raw_cut = util::ts(util::now() - chrono::Duration::days(p.retention_days as i64));
    let expired: i64 = db.conn.query_row("SELECT count(*) FROM raw_records WHERE coalesce(record_ts, captured_at) < ?1", [&raw_cut], |r| r.get(0))?;
    db.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
    Ok(
        json!({"resource_samples_pruned": pruned, "raw_records_past_retention": expired, "auto_purge": ctx.config.storage.auto_purge_expired, "action": if expired > 0 { "run `ccmem purge --expired --dry-run` to review" } else { "none" }}),
    )
}
