//! Per-project SQLite database: migrations, pragmas, meta, telemetry key.

use crate::app::Ctx;
use crate::error::Code;
use crate::registry::Project;
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::path::PathBuf;
use std::time::Duration;

pub const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_core", include_str!("../migrations/0001_core.sql")),
    ("0002_telemetry", include_str!("../migrations/0002_telemetry.sql")),
    ("0003_memory", include_str!("../migrations/0003_memory.sql")),
    ("0004_evaluation", include_str!("../migrations/0004_evaluation.sql")),
];

pub fn schema_version() -> i64 {
    MIGRATIONS.len() as i64
}

pub struct ProjectDb {
    pub conn: Connection,
    pub project: Project,
    #[allow(dead_code)] // diagnostics
    pub read_only: bool,
}

fn apply_pragmas(conn: &Connection, busy_ms: u64) -> Result<()> {
    conn.busy_timeout(Duration::from_millis(busy_ms))?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    Ok(())
}

impl ProjectDb {
    pub fn create(_ctx: &Ctx, project: &Project) -> Result<ProjectDb> {
        let path = project.db_path();
        let conn = Connection::open(&path)?;
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        apply_pragmas(&conn, 5000)?;
        let mut db = ProjectDb { conn, project: project.clone(), read_only: false };
        db.migrate()?;
        let key_path = project.store.join("telemetry.key");
        if !key_path.exists() {
            util::write_private_atomic(&key_path, &util::random_key())?;
        }
        let tx = db.conn.transaction()?;
        for (k, v) in [
            ("project_id", project.project_id.clone()),
            ("root", project.root.display().to_string()),
            ("enrolled_at", project.enrolled_at.clone()),
            ("policy_version", "1".to_string()),
            ("active_generation", "gen-0".to_string()),
        ] {
            tx.execute("INSERT OR IGNORE INTO project_meta(key, value) VALUES (?1, ?2)", params![k, v])?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO derived_generations(generation_id, kind, created_at, code_version, status, activated_at, manifest)
             VALUES ('gen-0', 'baseline', ?1, ?2, 'active', ?1, '{\"note\":\"empty baseline generation (no derived memory)\"}')",
            params![util::now_ts(), util::CODE_VERSION],
        )?;
        tx.commit()?;
        Ok(db)
    }

    /// Open read-write (migrating if needed). `busy_ms` bounds lock waits.
    pub fn open(project: &Project, busy_ms: u64) -> Result<ProjectDb> {
        let path = project.db_path();
        if !path.exists() {
            crate::bail_code!(Code::Integrity, "project database missing for {} (store unavailable?)", project.alias);
        }
        let conn = Connection::open(&path)?;
        apply_pragmas(&conn, busy_ms)?;
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        let mut db = ProjectDb { conn, project: project.clone(), read_only: false };
        db.migrate()?;
        Ok(db)
    }

    /// Read-only connection (dashboard/report/export). Never migrates or writes.
    pub fn open_read_only(project: &Project) -> Result<ProjectDb> {
        let path = project.db_path();
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).with_context(|| format!("open project DB read-only ({})", project.alias))?;
        apply_pragmas(&conn, 2000)?;
        Ok(ProjectDb { conn, project: project.clone(), read_only: true })
    }

    fn migrate(&mut self) -> Result<()> {
        let v: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v > schema_version() {
            crate::bail_code!(Code::Incompatible, "database schema {v} is newer than this binary supports ({})", schema_version());
        }
        for (i, (_name, sql)) in MIGRATIONS.iter().enumerate() {
            let target = i as i64 + 1;
            if v < target {
                let tx = self.conn.transaction()?;
                tx.execute_batch(sql)?;
                tx.execute_batch(&format!("PRAGMA user_version = {target};"))?;
                tx.commit()?;
            }
        }
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM project_meta WHERE key=?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
        conn.execute("INSERT INTO project_meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value])?;
        Ok(())
    }

    pub fn active_generation(&self) -> Result<String> {
        Ok(self.meta("active_generation")?.unwrap_or_else(|| "gen-0".into()))
    }

    /// Index generation label: increments on each rebuild.
    pub fn index_generation(&self) -> Result<String> {
        Ok(self.meta("index_generation")?.unwrap_or_else(|| "idx-1".into()))
    }

    pub fn telemetry_key(&self) -> Result<[u8; 32]> {
        let p = self.project.store.join("telemetry.key");
        let b = std::fs::read(&p).context("read telemetry key")?;
        if b.len() != 32 {
            crate::bail_code!(Code::Integrity, "telemetry key has unexpected size");
        }
        let mut k = [0u8; 32];
        k.copy_from_slice(&b);
        Ok(k)
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM project_settings WHERE key=?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn dirty_dir(&self) -> PathBuf {
        self.project.store.join("dirty")
    }

    pub fn storage_bytes(&self) -> u64 {
        let mut total = 0;
        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{}", self.project.db_path().display(), suffix));
            total += std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        }
        total
    }
}

pub fn record_change(conn: &Connection, kind: &str, target: &str, prior: Option<&str>, new: Option<&str>, reason: &str, actor: &str, evidence: Option<&str>) -> Result<String> {
    let id = util::new_id("chg");
    conn.execute(
        "INSERT INTO change_log(change_id, ts, kind, target, prior, new, reason, actor, evidence) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![id, util::now_ts(), kind, target, prior, new, reason, actor, evidence],
    )?;
    Ok(id)
}
