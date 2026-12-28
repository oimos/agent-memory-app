//! Runtime context: resolved global root, config, output mode.

use crate::config::Config;
use crate::util;
use anyhow::Result;
use serde::Serialize;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Ctx {
    pub root: PathBuf,
    pub config_path: PathBuf,
    pub config: Config,
    pub json: bool,
    pub quiet: bool,
    pub project_arg: Option<String>,
    /// Root was set explicitly (--home / CCMEM_HOME); generated integrations must pass it on.
    pub root_explicit: bool,
}

impl Ctx {
    pub fn new(home: Option<PathBuf>, config_path: Option<PathBuf>, json: bool, quiet: bool, project_arg: Option<String>) -> Result<Ctx> {
        let root_explicit = home.is_some() || std::env::var_os("CCMEM_HOME").is_some();
        let root = match home {
            Some(h) => util::canonicalize_lenient(&h)?,
            None => match std::env::var_os("CCMEM_HOME") {
                Some(h) => util::canonicalize_lenient(&PathBuf::from(h))?,
                None => util::home_dir()?.join(".local/share/ccmem"),
            },
        };
        let config_path = match config_path {
            Some(p) => util::absolutize(&p)?,
            None => root.join("config.toml"),
        };
        let config = Config::load(&config_path)?;
        Ok(Ctx { root, config_path, config, json, quiet, project_arg, root_explicit })
    }

    pub fn registry_path(&self) -> PathBuf {
        self.root.join("registry.sqlite3")
    }
    pub fn budget_path(&self) -> PathBuf {
        self.root.join("budget.sqlite3")
    }
    pub fn install_state_path(&self) -> PathBuf {
        self.root.join("install-state.json")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn backups_dir(&self) -> PathBuf {
        self.root.join("backups")
    }

    /// Ensure the private global root exists (0700). Mutating; callers in dry-run must not call.
    pub fn ensure_root(&self) -> Result<()> {
        util::create_private_dir(&self.root)?;
        util::create_private_dir(&self.logs_dir())?;
        if !self.config_path.exists() && self.config_path.starts_with(&self.root) {
            util::write_private_atomic(&self.config_path, crate::config::DEFAULT_CONFIG_TOML.as_bytes())?;
        }
        Ok(())
    }
}

/// Command output: human text plus structured data for `--json`.
pub struct Output {
    pub data: serde_json::Value,
    pub human: String,
}

impl Output {
    pub fn new<T: Serialize>(data: &T, human: impl Into<String>) -> Output {
        Output { data: serde_json::to_value(data).unwrap_or(serde_json::Value::Null), human: human.into() }
    }
    pub fn json_only<T: Serialize>(data: &T) -> Output {
        let v = serde_json::to_value(data).unwrap_or(serde_json::Value::Null);
        let human = serde_json::to_string_pretty(&v).unwrap_or_default();
        Output { data: v, human }
    }
}
