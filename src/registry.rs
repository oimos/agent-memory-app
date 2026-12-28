//! Global registry of explicitly enrolled projects, session pins and known source files.
//! Holds identifiers and paths only — never transcript text.

use crate::app::Ctx;
use crate::error::{Code, app_err};
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const REGISTRY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
  project_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  alias TEXT NOT NULL UNIQUE,
  root TEXT NOT NULL UNIQUE,
  store TEXT NOT NULL UNIQUE,
  enrolled_at TEXT NOT NULL,
  mode TEXT NOT NULL,
  state TEXT NOT NULL,
  retention_days INTEGER NOT NULL,
  policy TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS extra_roots (
  root TEXT PRIMARY KEY,
  project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  added_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_pins (
  session_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  pinned_at TEXT NOT NULL,
  via TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS known_files (
  path TEXT PRIMARY KEY,
  size INTEGER NOT NULL,
  mtime_ns INTEGER NOT NULL,
  session_id TEXT,
  owner TEXT NOT NULL,
  checked_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS quarantine (
  id INTEGER PRIMARY KEY,
  session_id TEXT,
  path TEXT,
  reason TEXT NOT NULL,
  at TEXT NOT NULL,
  resolved INTEGER NOT NULL DEFAULT 0,
  UNIQUE (session_id, path, reason)
);
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Policy {
    pub retention_days: u32,
    pub max_retention_days: u32,
    pub source_policy: String,
    pub provider_consent: bool,
    pub export_policy: String,
    pub allow_query_text_export: bool,
    pub allow_raw_read: bool,
    pub accepted_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Project {
    pub project_id: String,
    pub name: String,
    pub alias: String,
    pub root: PathBuf,
    pub store: PathBuf,
    pub enrolled_at: String,
    pub mode: String,
    pub state: String,
    pub retention_days: u32,
    pub policy: Policy,
}

impl Project {
    pub fn enabled(&self) -> bool {
        self.state == "enabled"
    }
    pub fn db_path(&self) -> PathBuf {
        self.store.join("memory.sqlite3")
    }
}

pub struct Registry {
    pub conn: Connection,
}

fn row_to_project(r: &rusqlite::Row) -> rusqlite::Result<Project> {
    let policy_s: String = r.get(9)?;
    let policy: Policy = serde_json::from_str(&policy_s).map_err(|e| rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(e)))?;
    Ok(Project {
        project_id: r.get(0)?,
        name: r.get(1)?,
        alias: r.get(2)?,
        root: PathBuf::from(r.get::<_, String>(3)?),
        store: PathBuf::from(r.get::<_, String>(4)?),
        enrolled_at: r.get(5)?,
        mode: r.get(6)?,
        state: r.get(7)?,
        retention_days: r.get(8)?,
        policy,
    })
}

const PROJECT_COLS: &str = "project_id, name, alias, root, store, enrolled_at, mode, state, retention_days, policy";

impl Registry {
    /// Open the registry. If it does not exist and `create` is false, returns an empty
    /// in-memory registry so read-only commands never create state.
    pub fn open(ctx: &Ctx, create: bool) -> Result<Registry> {
        let path = ctx.registry_path();
        let conn = if path.exists() {
            Connection::open(&path)?
        } else if create {
            ctx.ensure_root()?;
            let c = Connection::open(&path)?;
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            c
        } else {
            Connection::open_in_memory()?
        };
        conn.busy_timeout(std::time::Duration::from_millis(2000))?;
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        conn.execute_batch(REGISTRY_SCHEMA)?;
        Ok(Registry { conn })
    }

    pub fn list(&self) -> Result<Vec<Project>> {
        let mut st = self.conn.prepare(&format!("SELECT {PROJECT_COLS} FROM projects ORDER BY enrolled_at"))?;
        let v = st.query_map([], row_to_project)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn get(&self, id: &str) -> Result<Option<Project>> {
        Ok(self.conn.query_row(&format!("SELECT {PROJECT_COLS} FROM projects WHERE project_id=?1 OR alias=?1 OR name=?1"), [id], row_to_project).optional()?)
    }

    /// Longest canonical-ancestor match among enrolled roots and explicit extra roots.
    pub fn resolve_path(&self, path: &Path) -> Result<Option<Project>> {
        let canon = util::canonicalize_lenient(path)?;
        let mut best: Option<(usize, Project)> = None;
        for p in self.list()? {
            if util::path_within(&canon, &p.root) {
                let n = p.root.components().count();
                if best.as_ref().is_none_or(|(b, _)| n > *b) {
                    best = Some((n, p));
                }
            }
        }
        let mut st = self.conn.prepare("SELECT root, project_id FROM extra_roots")?;
        let extras: Vec<(String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        for (root, pid) in extras {
            let rp = PathBuf::from(&root);
            if util::path_within(&canon, &rp) {
                let n = rp.components().count();
                if best.as_ref().is_none_or(|(b, _)| n > *b)
                    && let Some(p) = self.get(&pid)?
                {
                    best = Some((n, p));
                }
            }
        }
        Ok(best.map(|(_, p)| p))
    }

    pub fn session_pin(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT project_id FROM session_pins WHERE session_id=?1", [session_id], |r| r.get(0)).optional()?)
    }

    /// Pin a session to a project at first association. Returns the effective pinned project.
    pub fn pin_session(&self, session_id: &str, project_id: &str, via: &str) -> Result<String> {
        self.conn.execute("INSERT OR IGNORE INTO session_pins(session_id, project_id, pinned_at, via) VALUES (?1,?2,?3,?4)", params![session_id, project_id, util::now_ts(), via])?;
        Ok(self.session_pin(session_id)?.unwrap_or_else(|| project_id.to_string()))
    }

    pub fn quarantine(&self, session_id: Option<&str>, path: Option<&str>, reason: &str) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO quarantine(session_id, path, reason, at) VALUES (?1,?2,?3,?4)", params![session_id, path, reason, util::now_ts()])?;
        Ok(())
    }

    pub fn set_state(&self, project_id: &str, state: &str) -> Result<()> {
        let n = self.conn.execute("UPDATE projects SET state=?2 WHERE project_id=?1", params![project_id, state])?;
        if n == 0 {
            crate::bail_code!(Code::NotFound, "project not found");
        }
        Ok(())
    }

    pub fn set_policy(&self, project_id: &str, policy: &Policy) -> Result<()> {
        let n = self.conn.execute("UPDATE projects SET policy=?2 WHERE project_id=?1", params![project_id, serde_json::to_string(policy)?])?;
        if n == 0 {
            crate::bail_code!(Code::NotFound, "project not found");
        }
        Ok(())
    }

    /// Unregister only: captured data in the store is preserved (use `purge` to delete it).
    pub fn unregister(&self, project_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM session_pins WHERE project_id=?1", [project_id])?;
        self.conn.execute("DELETE FROM extra_roots WHERE project_id=?1", [project_id])?;
        let n = self.conn.execute("DELETE FROM projects WHERE project_id=?1", [project_id])?;
        if n == 0 {
            crate::bail_code!(Code::NotFound, "project not found");
        }
        Ok(())
    }

    pub fn quarantine_count(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM quarantine WHERE resolved=0", [], |r| r.get(0))?)
    }
}

pub struct EnrollRequest {
    pub project: PathBuf,
    pub store: PathBuf,
    pub name: Option<String>,
    pub retention_days: u32,
    pub project_local: bool,
    pub add_git_exclude: bool,
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub struct EnrollResult {
    pub project_id: String,
    pub alias: String,
    pub root: String,
    pub store: String,
    pub created: bool,
    pub dry_run: bool,
    pub enrolled_at: String,
    pub notes: Vec<String>,
}

fn git_check_ignored(root: &Path, store: &Path) -> Result<Option<bool>> {
    if !root.join(".git").exists() {
        return Ok(None);
    }
    let out = std::process::Command::new("git").arg("-C").arg(root).arg("check-ignore").arg("-q").arg(store.join("memory.sqlite3")).output();
    match out {
        Ok(o) => Ok(Some(o.status.code() == Some(0))),
        Err(_) => Ok(None),
    }
}

pub fn enroll(ctx: &Ctx, req: &EnrollRequest) -> Result<EnrollResult> {
    let root = std::fs::canonicalize(&req.project).with_context(|| format!("project path {} does not exist", req.project.display()))?;
    if !root.is_dir() {
        crate::bail_code!(Code::Usage, "project path is not a directory");
    }
    if root.parent().is_none() || root == util::home_dir()? {
        crate::bail_code!(Code::PolicyBlocked, "refusing to enroll '/' or the home directory itself; choose a project directory");
    }
    if req.retention_days == 0 || req.retention_days > 3650 {
        crate::bail_code!(Code::Usage, "--retention-days must be between 1 and 3650");
    }
    let store = util::canonicalize_lenient(&req.store)?;
    let mut notes = Vec::new();

    for cd in ctx.config.claude_dirs()? {
        if util::path_within(&store, &cd) || util::path_within(&cd, &store) {
            crate::bail_code!(Code::PolicyBlocked, "store must not overlap a Claude configuration directory");
        }
    }
    if util::path_within(&root, &store) {
        crate::bail_code!(Code::PolicyBlocked, "project root must not be inside the store");
    }
    if util::path_within(&store, &root) {
        if !req.project_local {
            crate::bail_code!(Code::PolicyBlocked, "store is inside the project directory; pass --project-local to opt in (a private external path is preferred)");
        }
        match git_check_ignored(&root, &store)? {
            Some(true) => notes.push("project-local store is git-ignored".into()),
            Some(false) => {
                if req.add_git_exclude && !req.dry_run {
                    let excl = root.join(".git/info/exclude");
                    let rel = store.strip_prefix(&root).unwrap_or(&store);
                    let mut s = std::fs::read_to_string(&excl).unwrap_or_default();
                    if !s.ends_with('\n') && !s.is_empty() {
                        s.push('\n');
                    }
                    s.push_str(&format!("/{}/\n", rel.display()));
                    std::fs::write(&excl, s)?;
                    if git_check_ignored(&root, &store)? != Some(true) {
                        crate::bail_code!(Code::PolicyBlocked, "git exclusion did not take effect");
                    }
                    notes.push("added store to .git/info/exclude".into());
                } else {
                    crate::bail_code!(Code::PolicyBlocked, "project-local store is not git-ignored; rerun with --add-git-exclude or add it to .git/info/exclude");
                }
            }
            None => notes.push("no git repository detected for project-local store".into()),
        }
    }

    let reg = Registry::open(ctx, !req.dry_run)?;
    for p in reg.list()? {
        if p.root == root {
            if p.store == store {
                return Ok(EnrollResult {
                    project_id: p.project_id,
                    alias: p.alias,
                    root: root.display().to_string(),
                    store: store.display().to_string(),
                    created: false,
                    dry_run: req.dry_run,
                    enrolled_at: p.enrolled_at,
                    notes: vec!["already enrolled (idempotent)".into()],
                });
            }
            crate::bail_code!(Code::Conflict, "project is already enrolled with a different store ({}); use `ccmem projects show`", p.alias);
        }
        if util::path_within(&store, &p.store) || util::path_within(&p.store, &store) {
            crate::bail_code!(Code::Conflict, "store overlaps the store of project {}", p.alias);
        }
        if util::path_within(&store, &p.root) && !(req.project_local && util::path_within(&store, &root)) {
            crate::bail_code!(Code::Conflict, "store lies inside enrolled project {}", p.alias);
        }
        if util::path_within(&p.store, &root) {
            crate::bail_code!(Code::Conflict, "project root contains the store of {}", p.alias);
        }
        if util::path_within(&root, &p.root) {
            notes.push(format!("nested inside enrolled project {}; the longest root wins for sessions started here", p.alias));
        }
    }
    if store.exists() && std::fs::read_dir(&store)?.next().is_some() {
        crate::bail_code!(Code::Conflict, "store directory exists and is not empty; choose an empty or new directory");
    }

    let project_id = uuid::Uuid::new_v4().to_string();
    let name = req.name.clone().unwrap_or_else(|| root.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "project".into()));
    let n = reg.list()?.len() + 1;
    let alias = format!("project-{n}-{}", &project_id[..6]);
    let enrolled_at = util::now_ts();
    let policy = Policy {
        retention_days: req.retention_days,
        max_retention_days: req.retention_days,
        source_policy: "claude_code_transcripts_after_enrollment".into(),
        provider_consent: false,
        export_policy: "safe_metadata".into(),
        allow_query_text_export: false,
        allow_raw_read: false,
        accepted_at: enrolled_at.clone(),
    };
    let res = EnrollResult {
        project_id: project_id.clone(),
        alias: alias.clone(),
        root: root.display().to_string(),
        store: store.display().to_string(),
        created: !req.dry_run,
        dry_run: req.dry_run,
        enrolled_at: enrolled_at.clone(),
        notes,
    };
    if req.dry_run {
        return Ok(res);
    }
    util::create_private_dir(&store)?;
    for d in ["views", "views/working_sets", "snapshots", "exports", "dirty"] {
        util::create_private_dir(&store.join(d))?;
    }
    let project_toml = format!("# CCMEM project store marker (not authoritative; registry + DB are)\nproject_id = \"{project_id}\"\nalias = \"{alias}\"\nenrolled_at = \"{enrolled_at}\"\n");
    util::write_private_atomic(&store.join("project.toml"), project_toml.as_bytes())?;
    reg.conn.execute(
        &format!("INSERT INTO projects({PROJECT_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"),
        params![
            project_id,
            name,
            alias,
            root.display().to_string(),
            store.display().to_string(),
            enrolled_at,
            if req.project_local { "project_local" } else { "external_store" },
            "enabled",
            req.retention_days,
            serde_json::to_string(&policy)?
        ],
    )?;
    let project = reg.get(&project_id)?.context("project vanished")?;
    crate::store::ProjectDb::create(ctx, &project)?;
    Ok(res)
}

/// Select an enrolled project from `--project` (id/alias/name/path) or current directory.
pub fn select_project(ctx: &Ctx, reg: &Registry) -> Result<Project> {
    if let Some(arg) = &ctx.project_arg {
        if let Some(p) = reg.get(arg)? {
            return Ok(p);
        }
        let pb = PathBuf::from(arg);
        if (arg.contains('/') || arg.starts_with('.'))
            && let Some(p) = reg.resolve_path(&pb)?
        {
            return Ok(p);
        }
        return Err(app_err(Code::NotEnrolled, "selected project is not enrolled"));
    }
    let cwd = std::env::current_dir()?;
    reg.resolve_path(&cwd)?.ok_or_else(|| app_err(Code::NotEnrolled, "current directory is not inside an enrolled project (ccmem is default-deny; use `ccmem init`)"))
}
