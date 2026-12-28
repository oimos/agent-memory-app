//! Global model-budget ledger (`budget.sqlite3`): explicit allowances per period/timezone,
//! conservative reservations keyed by job ID, settlement with observed usage, uncertain
//! states held for review. A missing allowance means blocked, never unlimited.

use crate::app::Ctx;
use crate::error::Code;
use crate::util;
use anyhow::Result;
use chrono::TimeZone;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS allowances (
  scope TEXT PRIMARY KEY,
  period TEXT NOT NULL,
  model TEXT NOT NULL,
  input_limit INTEGER NOT NULL,
  output_limit INTEGER NOT NULL,
  cache_read_limit INTEGER,
  cache_write_limit INTEGER,
  max_jobs INTEGER,
  paused INTEGER NOT NULL DEFAULT 0,
  basis TEXT NOT NULL,
  set_by TEXT NOT NULL,
  set_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS reservations (
  reservation_id TEXT PRIMARY KEY,
  job_id TEXT NOT NULL UNIQUE,
  project_id TEXT NOT NULL,
  model TEXT NOT NULL,
  period_key TEXT NOT NULL,
  reserved_input INTEGER NOT NULL,
  reserved_output INTEGER NOT NULL,
  actual_input INTEGER,
  actual_output INTEGER,
  actual_cache_read INTEGER,
  actual_cache_write INTEGER,
  usage_schema TEXT,
  resolved_model TEXT,
  state TEXT NOT NULL,
  created_at TEXT NOT NULL,
  settled_at TEXT,
  note TEXT
);
CREATE INDEX IF NOT EXISTS reservations_period ON reservations(period_key, state);
";

pub fn open(ctx: &Ctx, create: bool) -> Result<Option<Connection>> {
    let p = ctx.budget_path();
    if !p.exists() && !create {
        return Ok(None);
    }
    ctx.ensure_root()?;
    let existed = p.exists();
    let c = Connection::open(&p)?;
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    }
    c.busy_timeout(std::time::Duration::from_millis(5000))?;
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    c.execute_batch(SCHEMA)?;
    Ok(Some(c))
}

pub fn period_key(ctx: &Ctx, period: &str, now: chrono::DateTime<chrono::Utc>) -> Result<String> {
    let tz: chrono_tz::Tz = ctx.config.budget.timezone.parse().map_err(|_| crate::error::app_err(Code::Usage, "invalid budget timezone"))?;
    let local = tz.from_utc_datetime(&now.naive_utc());
    Ok(match period {
        "daily" => local.format("%Y-%m-%d").to_string(),
        "monthly" => local.format("%Y-%m").to_string(),
        _ => crate::bail_code!(Code::Usage, "period must be daily|monthly"),
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Allowance {
    pub scope: String,
    pub period: String,
    pub model: String,
    pub input_limit: i64,
    pub output_limit: i64,
    pub cache_read_limit: Option<i64>,
    pub cache_write_limit: Option<i64>,
    pub max_jobs: Option<i64>,
    pub paused: bool,
    pub basis: String,
}

fn get_allowance(c: &Connection, scope: &str) -> Result<Option<Allowance>> {
    Ok(c.query_row("SELECT scope, period, model, input_limit, output_limit, cache_read_limit, cache_write_limit, max_jobs, paused, basis FROM allowances WHERE scope=?1", [scope], |r| {
        Ok(Allowance {
            scope: r.get(0)?,
            period: r.get(1)?,
            model: r.get(2)?,
            input_limit: r.get(3)?,
            output_limit: r.get(4)?,
            cache_read_limit: r.get(5)?,
            cache_write_limit: r.get(6)?,
            max_jobs: r.get(7)?,
            paused: r.get::<_, i64>(8)? != 0,
            basis: r.get(9)?,
        })
    })
    .optional()?)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Committed {
    pub settled_input: i64,
    pub settled_output: i64,
    pub settled_cache_read: i64,
    pub settled_cache_write: i64,
    pub reserved_input: i64,
    pub reserved_output: i64,
    pub uncertain_input: i64,
    pub uncertain_output: i64,
    pub jobs: i64,
}

fn committed(c: &Connection, period_key: &str, project: Option<&str>) -> Result<Committed> {
    let mut st = c.prepare(
        "SELECT state, reserved_input, reserved_output, coalesce(actual_input,0), coalesce(actual_output,0), coalesce(actual_cache_read,0), coalesce(actual_cache_write,0)
         FROM reservations WHERE period_key=?1 AND (?2 IS NULL OR project_id=?2) AND state != 'released'",
    )?;
    let mut out = Committed::default();
    for r in st.query_map(params![period_key, project], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?))
    })? {
        let (s, ri, ro, ai, ao, acr, acw) = r?;
        out.jobs += 1;
        match s.as_str() {
            "settled" => {
                out.settled_input += ai;
                out.settled_output += ao;
                out.settled_cache_read += acr;
                out.settled_cache_write += acw;
            }
            "uncertain" => {
                // Conservative: count the full reservation (never zero).
                out.uncertain_input += ri.max(ai);
                out.uncertain_output += ro.max(ao);
            }
            _ => {
                out.reserved_input += ri;
                out.reserved_output += ro;
            }
        }
    }
    Ok(out)
}

impl Committed {
    fn input(&self) -> i64 {
        self.settled_input + self.reserved_input + self.uncertain_input
    }
    fn output(&self) -> i64 {
        self.settled_output + self.reserved_output + self.uncertain_output
    }
}

#[derive(Debug, Serialize)]
pub struct Reservation {
    pub reservation_id: String,
    pub period_key: String,
    pub reserved_input: i64,
    pub reserved_output: i64,
}

/// Reserve worst-case permitted usage for one job. Serialized with BEGIN IMMEDIATE so
/// simultaneous projects cannot both pass the same remaining allowance. Idempotent per job.
pub fn reserve(ctx: &Ctx, project_id: &str, job_id: &str, model: &str, est_input: i64, max_output: i64) -> Result<Reservation> {
    if !ctx.config.budget.automation_enabled {
        crate::bail_code!(Code::BudgetBlocked, "budget.automation_enabled=false (default): model jobs are blocked");
    }
    let mut c = open(ctx, true)?.expect("budget db");
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some((rid, pk, ri, ro, state)) = tx
        .query_row("SELECT reservation_id, period_key, reserved_input, reserved_output, state FROM reservations WHERE job_id=?1", [job_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?))
        })
        .optional()?
    {
        if state == "reserved" {
            return Ok(Reservation { reservation_id: rid, period_key: pk, reserved_input: ri, reserved_output: ro });
        }
        crate::bail_code!(Code::Conflict, "job {job_id} already has a {state} reservation; refusing duplicate spend");
    }
    let global = get_allowance(&tx, "global")?.ok_or_else(|| crate::error::app_err(Code::BudgetBlocked, "no global allowance configured (missing allowance = blocked)"))?;
    let proj = get_allowance(&tx, project_id)?;
    let ri = est_input + ctx.config.budget.reservation_overhead_tokens as i64;
    let ro = max_output;
    for a in std::iter::once(&global).chain(proj.iter()) {
        if a.paused {
            crate::bail_code!(Code::BudgetBlocked, "allowance '{}' is paused", if a.scope == "global" { "global" } else { "project" });
        }
        if a.model != model {
            crate::bail_code!(Code::BudgetBlocked, "allowance model '{}' does not match requested model '{}' (no fallback)", a.model, model);
        }
        let pk = period_key(ctx, &a.period, util::now())?;
        let used = committed(&tx, &pk, if a.scope == "global" { None } else { Some(project_id) })?;
        if used.input() + ri > a.input_limit || used.output() + ro > a.output_limit {
            crate::bail_code!(
                Code::BudgetBlocked,
                "budget exhausted for {} period {pk}: input {}+{ri}>{} or output {}+{ro}>{}",
                if a.scope == "global" { "global" } else { "project" },
                used.input(),
                a.input_limit,
                used.output(),
                a.output_limit
            );
        }
        if let Some(mj) = a.max_jobs
            && used.jobs + 1 > mj
        {
            crate::bail_code!(Code::BudgetBlocked, "max jobs per period reached");
        }
    }
    let pk = period_key(ctx, &global.period, util::now())?;
    let rid = util::new_id("rsv");
    tx.execute(
        "INSERT INTO reservations(reservation_id, job_id, project_id, model, period_key, reserved_input, reserved_output, state, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,'reserved',?8)",
        params![rid, job_id, project_id, model, pk, ri, ro, util::now_ts()],
    )?;
    tx.commit()?;
    Ok(Reservation { reservation_id: rid, period_key: pk, reserved_input: ri, reserved_output: ro })
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageObs {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub schema: String,
    pub resolved_model: Option<String>,
}

/// Settle with observed usage. Missing usage keeps the conservative reservation (uncertain).
pub fn settle(ctx: &Ctx, job_id: &str, usage: Option<&UsageObs>, note: &str) -> Result<String> {
    let c = open(ctx, true)?.expect("budget db");
    let state = match usage {
        Some(u) if u.input.is_some() && u.output.is_some() => "settled",
        _ => "uncertain",
    };
    c.execute(
        "UPDATE reservations SET state=?2, actual_input=?3, actual_output=?4, actual_cache_read=?5, actual_cache_write=?6, usage_schema=?7, resolved_model=?8, settled_at=?9, note=?10 WHERE job_id=?1 AND state='reserved'",
        params![
            job_id, state, usage.and_then(|u| u.input), usage.and_then(|u| u.output), usage.and_then(|u| u.cache_read), usage.and_then(|u| u.cache_write),
            usage.map(|u| u.schema.clone()), usage.and_then(|u| u.resolved_model.clone()), util::now_ts(), note
        ],
    )?;
    Ok(state.into())
}

/// Release a reservation only when the provider was provably never invoked.
pub fn release(ctx: &Ctx, job_id: &str, note: &str) -> Result<()> {
    if let Some(c) = open(ctx, false)? {
        c.execute("UPDATE reservations SET state='released', settled_at=?2, note=?3 WHERE job_id=?1 AND state='reserved'", params![job_id, util::now_ts(), note])?;
    }
    Ok(())
}

/// Mark an existing reservation uncertain (crash/unknown outcome) — never auto-released.
pub fn mark_uncertain(ctx: &Ctx, job_id: &str, note: &str) -> Result<()> {
    if let Some(c) = open(ctx, false)? {
        c.execute("UPDATE reservations SET state='uncertain', settled_at=?2, note=?3 WHERE job_id=?1 AND state='reserved'", params![job_id, util::now_ts(), note])?;
    }
    Ok(())
}

pub struct SetArgs {
    pub scope: String,
    pub period: String,
    pub model: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub max_jobs: Option<i64>,
    pub basis: String,
}

pub fn set(ctx: &Ctx, a: &SetArgs) -> Result<Value> {
    if a.input < 0 || a.output < 0 {
        crate::bail_code!(Code::Usage, "limits must be >= 0");
    }
    period_key(ctx, &a.period, util::now())?;
    if !ctx.config.provider.allowed_models.contains(&a.model) {
        crate::bail_code!(Code::PolicyBlocked, "model '{}' is not in provider.allowed_models", a.model);
    }
    let c = open(ctx, true)?.expect("budget db");
    let prior = get_allowance(&c, &a.scope)?;
    c.execute(
        "INSERT INTO allowances(scope, period, model, input_limit, output_limit, cache_read_limit, cache_write_limit, max_jobs, paused, basis, set_by, set_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,0,?9,'human',?10)
         ON CONFLICT(scope) DO UPDATE SET period=excluded.period, model=excluded.model, input_limit=excluded.input_limit, output_limit=excluded.output_limit,
           cache_read_limit=excluded.cache_read_limit, cache_write_limit=excluded.cache_write_limit, max_jobs=excluded.max_jobs, basis=excluded.basis, set_by='human', set_at=excluded.set_at",
        params![a.scope, a.period, a.model, a.input, a.output, a.cache_read, a.cache_write, a.max_jobs, a.basis, util::now_ts()],
    )?;
    Ok(json!({"scope": a.scope, "prior": prior, "new": get_allowance(&c, &a.scope)?, "note": "Local admission-control allowance; not an authoritative company quota."}))
}

pub fn pause(ctx: &Ctx, scope: &str, paused: bool) -> Result<Value> {
    let c = open(ctx, true)?.expect("budget db");
    let n = c.execute("UPDATE allowances SET paused=?2 WHERE scope=?1", params![scope, paused as i64])?;
    if n == 0 {
        crate::bail_code!(Code::NotFound, "no allowance for scope");
    }
    Ok(json!({"scope": scope, "paused": paused}))
}

pub fn status(ctx: &Ctx) -> Result<Value> {
    let automation = ctx.config.budget.automation_enabled;
    let Some(c) = open(ctx, false)? else {
        return Ok(json!({"automation_enabled": automation, "allowances": [], "state": "blocked_no_allowance", "timezone": ctx.config.budget.timezone}));
    };
    let mut out = Vec::new();
    let scopes: Vec<String> = c.prepare("SELECT scope FROM allowances ORDER BY scope")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for s in scopes {
        let a = get_allowance(&c, &s)?.unwrap();
        let pk = period_key(ctx, &a.period, util::now())?;
        let used = committed(&c, &pk, if s == "global" { None } else { Some(s.as_str()) })?;
        out.push(json!({
            "scope": if s == "global" { "global".to_string() } else { format!("project:{s}") },
            "allowance": a, "period_key": pk, "committed": used,
            "remaining_input": a.input_limit - used.input(), "remaining_output": a.output_limit - used.output(),
        }));
    }
    let uncertain: i64 = c.query_row("SELECT count(*) FROM reservations WHERE state='uncertain'", [], |r| r.get(0))?;
    let has_global = out.iter().any(|o| o["scope"] == "global");
    Ok(json!({
        "automation_enabled": automation,
        "timezone": ctx.config.budget.timezone,
        "allowances": out,
        "uncertain_reservations": uncertain,
        "state": if !automation { "disabled" } else if !has_global { "blocked_no_allowance" } else { "configured" },
        "basis_note": "Usage is admission control from locally observed/estimated tokens, not an exact provider quota."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(dir: &std::path::Path, automation: bool) -> Ctx {
        let mut c = Ctx::new(Some(dir.to_path_buf()), None, true, true, None).unwrap();
        c.config.budget.automation_enabled = automation;
        c
    }

    #[test]
    fn missing_allowance_blocks() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path(), true);
        let e = reserve(&c, "p1", "j1", "haiku", 100, 100).unwrap_err();
        assert_eq!(crate::error::code_of(&e), Code::BudgetBlocked);
    }

    #[test]
    fn disabled_automation_blocks() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path(), false);
        let e = reserve(&c, "p1", "j1", "haiku", 1, 1).unwrap_err();
        assert_eq!(crate::error::code_of(&e), Code::BudgetBlocked);
    }

    fn set_global(c: &Ctx, input: i64, output: i64) {
        set(c, &SetArgs { scope: "global".into(), period: "monthly".into(), model: "haiku".into(), input, output, cache_read: None, cache_write: None, max_jobs: None, basis: "test".into() }).unwrap();
    }

    #[test]
    fn zero_limit_and_boundary() {
        let d = tempfile::tempdir().unwrap();
        let mut c = ctx(d.path(), true);
        c.config.budget.reservation_overhead_tokens = 0;
        set_global(&c, 0, 0);
        assert!(reserve(&c, "p", "j0", "haiku", 1, 1).is_err());
        set_global(&c, 100, 50);
        assert!(reserve(&c, "p", "j1", "haiku", 100, 50).is_ok()); // exactly at boundary
        assert!(reserve(&c, "p", "j2", "haiku", 1, 0).is_err());
        // idempotent per job
        assert!(reserve(&c, "p", "j1", "haiku", 100, 50).is_ok());
    }

    #[test]
    fn uncertain_counts_full_and_model_mismatch() {
        let d = tempfile::tempdir().unwrap();
        let mut c = ctx(d.path(), true);
        c.config.budget.reservation_overhead_tokens = 0;
        set_global(&c, 150, 100);
        reserve(&c, "p", "j1", "haiku", 100, 50).unwrap();
        assert_eq!(settle(&c, "j1", None, "no usage").unwrap(), "uncertain");
        assert!(reserve(&c, "p", "j2", "haiku", 60, 10).is_err());
        let e = reserve(&c, "p", "j3", "sonnet", 1, 1).unwrap_err();
        assert_eq!(crate::error::code_of(&e), Code::BudgetBlocked);
        // settled job frees the unused part
        let u = UsageObs { input: Some(10), output: Some(5), schema: "t".into(), ..Default::default() };
        reserve(&c, "p", "j4", "haiku", 40, 40).unwrap_or_else(|_| panic!("should fit 100+40<=150"));
        assert_eq!(settle(&c, "j4", Some(&u), "ok").unwrap(), "settled");
        assert!(reserve(&c, "p", "j5", "haiku", 30, 10).is_ok());
    }

    #[test]
    fn month_transition_in_timezone() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path(), true);
        // 2026-12-31T15:30Z is 2027-01-01 00:30 in Asia/Tokyo
        let t = chrono::Utc.with_ymd_and_hms(2026, 12, 31, 15, 30, 0).unwrap();
        assert_eq!(period_key(&c, "monthly", t).unwrap(), "2027-01");
        let t2 = chrono::Utc.with_ymd_and_hms(2026, 12, 31, 14, 59, 0).unwrap();
        assert_eq!(period_key(&c, "monthly", t2).unwrap(), "2026-12");
        assert_eq!(period_key(&c, "daily", t).unwrap(), "2027-01-01");
    }

    #[test]
    fn project_allowance_and_pause() {
        let d = tempfile::tempdir().unwrap();
        let mut c = ctx(d.path(), true);
        c.config.budget.reservation_overhead_tokens = 0;
        set_global(&c, 1000, 1000);
        set(&c, &SetArgs { scope: "pA".into(), period: "monthly".into(), model: "haiku".into(), input: 50, output: 50, cache_read: None, cache_write: None, max_jobs: None, basis: "t".into() })
            .unwrap();
        assert!(reserve(&c, "pA", "a1", "haiku", 50, 10).is_ok());
        assert!(reserve(&c, "pA", "a2", "haiku", 1, 1).is_err());
        assert!(reserve(&c, "pB", "b1", "haiku", 500, 10).is_ok());
        pause(&c, "global", true).unwrap();
        assert!(reserve(&c, "pB", "b2", "haiku", 1, 1).is_err());
    }
}
