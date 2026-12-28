//! Global configuration (`<root>/config.toml`). Unknown keys fail predictably.
//! Secrets are never stored here.

use crate::util;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub schema_version: u32,
    pub collector: Collector,
    pub sources: Sources,
    pub storage: Storage,
    pub memory: Memory,
    pub retrieval: Retrieval,
    pub telemetry: Telemetry,
    pub scheduler: Scheduler,
    pub encoding: Encoding,
    pub consolidation: Consolidation,
    pub provider: Provider,
    pub budget: Budget,
    pub dashboard: Dashboard,
    pub export: Export,
    pub evaluation: Evaluation,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            schema_version: CONFIG_SCHEMA_VERSION,
            collector: Collector::default(),
            sources: Sources::default(),
            storage: Storage::default(),
            memory: Memory::default(),
            retrieval: Retrieval::default(),
            telemetry: Telemetry::default(),
            scheduler: Scheduler::default(),
            encoding: Encoding::default(),
            consolidation: Consolidation::default(),
            provider: Provider::default(),
            budget: Budget::default(),
            dashboard: Dashboard::default(),
            export: Export::default(),
            evaluation: Evaluation::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Collector {
    pub reconciliation_interval_hours: u32,
    pub sync_on_hooks: bool,
    pub recovery_on_startup: bool,
    pub sync_before_retrieval: bool,
    pub hook_time_budget_ms: u64,
    pub query_sync_time_budget_ms: u64,
    pub capture_hook_content: bool,
    pub backfill_on_init: bool,
    pub batch_records: usize,
    pub chunk_bytes: usize,
}
impl Default for Collector {
    fn default() -> Self {
        Collector {
            reconciliation_interval_hours: 3,
            sync_on_hooks: true,
            recovery_on_startup: true,
            sync_before_retrieval: true,
            hook_time_budget_ms: 200,
            query_sync_time_budget_ms: 1500,
            capture_hook_content: false,
            backfill_on_init: false,
            batch_records: 2000,
            chunk_bytes: 1 << 20,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sources {
    /// Claude configuration roots whose `projects/` directory may contain transcripts.
    /// Never assumed beyond this list. `~` is expanded.
    pub claude_config_dirs: Vec<String>,
    pub discovery_max_files_per_run: usize,
    pub header_probe_bytes: usize,
    pub include_subagents: bool,
}
impl Default for Sources {
    fn default() -> Self {
        Sources { claude_config_dirs: vec!["~/.claude".into()], discovery_max_files_per_run: 2000, header_probe_bytes: 65536, include_subagents: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Storage {
    pub max_record_bytes: usize,
    pub max_indexed_chars_per_event: usize,
    pub chunk_chars: usize,
    pub telemetry_retention_days: u32,
    pub auto_purge_expired: bool,
}
impl Default for Storage {
    fn default() -> Self {
        Storage { max_record_bytes: 16 * 1024 * 1024, max_indexed_chars_per_event: 400_000, chunk_chars: 2000, telemetry_retention_days: 180, auto_purge_expired: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Memory {
    pub bootstrap_target_tokens: u64,
    pub bootstrap_max_chars: usize,
    pub bootstrap_max_items: usize,
    pub project_core_target_tokens: u64,
    pub project_core_max_tokens: u64,
    pub working_set_target_tokens: u64,
    pub working_set_max_tokens: u64,
    pub context_default_tokens: u64,
    pub load_project_core_on_demand: bool,
    pub admission_min_score: f64,
}
impl Default for Memory {
    fn default() -> Self {
        Memory {
            bootstrap_target_tokens: 750,
            bootstrap_max_chars: 8000,
            bootstrap_max_items: 5,
            project_core_target_tokens: 3000,
            project_core_max_tokens: 6000,
            working_set_target_tokens: 5000,
            working_set_max_tokens: 10000,
            context_default_tokens: 2500,
            load_project_core_on_demand: true,
            admission_min_score: 1.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retrieval {
    pub strategy: String,
    pub limit: usize,
    pub max_limit: usize,
    pub search_max_estimated_tokens: u64,
    pub read_max_estimated_tokens: u64,
    pub read_around_default: usize,
    pub max_estimated_tokens: u64,
    pub max_return_bytes: usize,
    pub snippet_chars: usize,
    pub allow_cross_project: bool,
    pub rrf_k: f64,
}
impl Default for Retrieval {
    fn default() -> Self {
        Retrieval {
            strategy: "hybrid-evidence-v1".into(),
            limit: 5,
            max_limit: 50,
            search_max_estimated_tokens: 1500,
            read_max_estimated_tokens: 4000,
            read_around_default: 5,
            max_estimated_tokens: 10000,
            max_return_bytes: 65536,
            snippet_chars: 280,
            allow_cross_project: false,
            rrf_k: 60.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Telemetry {
    pub capture_query_text: bool,
    pub capture_raw_feedback_text: bool,
    pub external_telemetry: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Scheduler {
    pub provider: String,
    pub run_at_load: bool,
    pub hours: Vec<u32>,
    pub max_concurrent_llm_jobs: u32,
    pub label: String,
    /// Override for tests; default `/bin/launchctl`.
    pub launchctl_path: String,
    pub maintenance_time_budget_ms: u64,
}
impl Default for Scheduler {
    fn default() -> Self {
        Scheduler {
            provider: "launchd".into(),
            run_at_load: true,
            hours: vec![0, 3, 6, 9, 12, 15, 18, 21],
            max_concurrent_llm_jobs: 1,
            label: "dev.ccmem.maintenance".into(),
            launchctl_path: "/bin/launchctl".into(),
            maintenance_time_budget_ms: 60_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Encoding {
    pub enabled: bool,
    pub provider: String,
    pub model: String,
    pub min_idle_minutes: u32,
    pub max_jobs_per_maintenance: u32,
    pub max_input_estimated_tokens: u64,
    pub max_output_target_tokens: u64,
    pub min_interval_hours: u32,
    pub min_new_events: usize,
    pub tool_output_truncate_chars: usize,
}
impl Default for Encoding {
    fn default() -> Self {
        Encoding {
            enabled: false,
            provider: "none".into(),
            model: "haiku".into(),
            min_idle_minutes: 30,
            max_jobs_per_maintenance: 1,
            max_input_estimated_tokens: 20000,
            max_output_target_tokens: 1000,
            min_interval_hours: 24,
            min_new_events: 4,
            tool_output_truncate_chars: 1500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Consolidation {
    pub enabled: bool,
    pub min_pending_summaries: usize,
    pub incremental: bool,
    pub require_review: bool,
}
impl Default for Consolidation {
    fn default() -> Self {
        Consolidation { enabled: false, min_pending_summaries: 5, incremental: true, require_review: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Provider {
    /// "none" | "mock" | "claude_cli"
    pub kind: String,
    /// Absolute path to the approved Claude CLI (claude_cli only).
    pub claude_path: String,
    /// Must be set true by the human after confirming the approved enterprise route.
    pub route_approved: bool,
    pub approved_by: String,
    pub approved_at: String,
    /// Model IDs/aliases the provider may request. Anything else is refused.
    pub allowed_models: Vec<String>,
    /// Substrings a reported resolved model must contain (e.g. "haiku"). Empty = record only.
    pub expected_model_family: String,
    pub timeout_secs: u64,
    pub max_stdout_bytes: usize,
    /// Mock behaviour for tests: normal | invalid_json | bad_evidence | no_new_info |
    /// error_retryable | uncertain | model_mismatch | missing_usage
    pub mock_behavior: String,
}
impl Default for Provider {
    fn default() -> Self {
        Provider {
            kind: "none".into(),
            claude_path: String::new(),
            route_approved: false,
            approved_by: String::new(),
            approved_at: String::new(),
            allowed_models: vec!["haiku".into()],
            expected_model_family: "haiku".into(),
            timeout_secs: 120,
            max_stdout_bytes: 262_144,
            mock_behavior: "normal".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Budget {
    pub automation_enabled: bool,
    pub timezone: String,
    pub track_cache_read: bool,
    pub track_cache_write: bool,
    /// Fixed overhead added to every reservation (system prompt, tool schema), estimated tokens.
    pub reservation_overhead_tokens: u64,
}
impl Default for Budget {
    fn default() -> Self {
        Budget { automation_enabled: false, timezone: "Asia/Tokyo".into(), track_cache_read: true, track_cache_write: true, reservation_overhead_tokens: 4000 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Dashboard {
    pub listen_host: String,
    pub idle_timeout_minutes: u64,
    pub open_browser: bool,
    pub page_size: usize,
}
impl Default for Dashboard {
    fn default() -> Self {
        Dashboard { listen_host: "127.0.0.1".into(), idle_timeout_minutes: 15, open_browser: true, page_size: 50 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Export {
    pub default_profile: String,
    pub allow_query_text: bool,
    pub allow_raw: bool,
}
impl Default for Export {
    fn default() -> Self {
        Export { default_profile: "safe_metadata".into(), allow_query_text: false, allow_raw: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Evaluation {
    /// Evaluation-specific switch for task evaluation that calls a provider (default off).
    pub enabled: bool,
    /// Additionally required when provider.kind = claude_cli (live paid calls).
    pub live_model_enabled: bool,
    pub require_review_for_activation: bool,
    /// Model alias used for task evaluation (must be in provider.allowed_models).
    pub model: String,
    /// Hard cap on evaluated cases per run; the rest are recorded as not_run.
    pub max_cases: usize,
    pub max_output_tokens: u64,
    /// Run-level cap on estimated input tokens (0 = only the budget allowance applies).
    pub max_total_input_tokens: u64,
    /// Retrieval hops per case in the controlled harness (v1 executes one bounded hop).
    pub max_hops: u32,
    /// Same total retrieval budget for every mode (estimated tokens).
    pub retrieval_token_budget: u64,
    /// Compare gates (review aids, never automatic activation).
    pub gate_max_latency_regression_pct: f64,
    pub gate_max_bytes_regression_pct: f64,
}
impl Default for Evaluation {
    fn default() -> Self {
        Evaluation {
            enabled: false,
            live_model_enabled: false,
            require_review_for_activation: true,
            model: "haiku".into(),
            max_cases: 30,
            max_output_tokens: 400,
            max_total_input_tokens: 0,
            max_hops: 3,
            retrieval_token_budget: 3000,
            gate_max_latency_regression_pct: 50.0,
            gate_max_bytes_regression_pct: 25.0,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        if !path.exists() {
            return Ok(Config::default());
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
        let cfg: Config = toml::from_str(&text).map_err(|e| crate::error::app_err(crate::error::Code::Usage, format!("invalid config {}: {e}", path.display())))?;
        if cfg.schema_version != CONFIG_SCHEMA_VERSION {
            crate::bail_code!(crate::error::Code::Usage, "unsupported config schema_version {} (expected {})", cfg.schema_version, CONFIG_SCHEMA_VERSION);
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        use crate::error::{Code, app_err};
        if self.dashboard.listen_host != "127.0.0.1" && self.dashboard.listen_host != "::1" {
            return Err(app_err(Code::PolicyBlocked, "dashboard.listen_host must be a loopback address (127.0.0.1 or ::1)"));
        }
        if self.retrieval.allow_cross_project {
            return Err(app_err(Code::PolicyBlocked, "retrieval.allow_cross_project=true is not supported in v1"));
        }
        if self.telemetry.external_telemetry {
            return Err(app_err(Code::PolicyBlocked, "external telemetry is not supported"));
        }
        if self.memory.bootstrap_max_chars > 9000 {
            return Err(app_err(Code::Usage, "memory.bootstrap_max_chars must stay below the 10,000-char hook cap (<= 9000)"));
        }
        let ev = &self.evaluation;
        if ev.max_cases == 0 || ev.max_cases > 500 || ev.max_output_tokens == 0 || ev.max_output_tokens > 4000 || ev.retrieval_token_budget < 100 || ev.retrieval_token_budget > 20_000 {
            return Err(app_err(Code::Usage, "evaluation.max_cases (1..500), max_output_tokens (1..4000) or retrieval_token_budget (100..20000) out of range"));
        }
        if self.retrieval.max_limit > 200 || self.retrieval.limit == 0 {
            return Err(app_err(Code::Usage, "retrieval.limit/max_limit out of range"));
        }
        if !matches!(self.provider.kind.as_str(), "none" | "mock" | "claude_cli") {
            return Err(app_err(Code::Usage, "provider.kind must be none|mock|claude_cli"));
        }
        if self.scheduler.hours.iter().any(|h| *h > 23) {
            return Err(app_err(Code::Usage, "scheduler.hours must be 0..23"));
        }
        crate::retrieval::Strategy::parse(&self.retrieval.strategy)?;
        self.budget.timezone.parse::<chrono_tz::Tz>().map_err(|_| app_err(Code::Usage, "budget.timezone is not a valid IANA timezone"))?;
        Ok(())
    }

    pub fn claude_dirs(&self) -> Result<Vec<PathBuf>> {
        self.sources.claude_config_dirs.iter().map(|s| util::expand_tilde(s).and_then(|p| util::canonicalize_lenient(&p))).collect()
    }

    /// Non-secret, allowlisted view for `config show --safe` and exports.
    pub fn safe_json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        // Paths and approver identity are not exported.
        if let Some(s) = v.get_mut("sources") {
            s["claude_config_dirs"] = serde_json::json!(format!("<{} configured roots>", self.sources.claude_config_dirs.len()));
        }
        if let Some(p) = v.get_mut("provider") {
            p["claude_path"] = serde_json::json!(if self.provider.claude_path.is_empty() { "<unset>" } else { "<set>" });
            p["approved_by"] = serde_json::json!(if self.provider.approved_by.is_empty() { "<unset>" } else { "<set>" });
        }
        if let Some(s) = v.get_mut("scheduler") {
            s["launchctl_path"] = serde_json::json!("<path>");
        }
        v
    }

    pub fn hash(&self) -> String {
        util::short_hash(self.safe_json().to_string().as_bytes(), 16)
    }
}

pub const DEFAULT_CONFIG_TOML: &str = r#"# CCMEM global configuration. Generated by `ccmem init`.
# All automated model work is OFF. Unknown keys are rejected.
schema_version = 1

[collector]
# No resident worker, no minute polling. launchd (optional) runs every 3 hours.
reconciliation_interval_hours = 3
sync_on_hooks = true
recovery_on_startup = true
sync_before_retrieval = true
hook_time_budget_ms = 200
query_sync_time_budget_ms = 1500
capture_hook_content = false
backfill_on_init = false

[sources]
# Only these Claude config roots (their projects/ subdirectory) are ever scanned.
claude_config_dirs = ["~/.claude"]

[storage]
max_record_bytes = 16777216
# Larger records are reported as gaps, never silently dropped.

[memory]
bootstrap_target_tokens = 750
bootstrap_max_chars = 8000

[retrieval]
strategy = "hybrid-evidence-v1"
limit = 5
search_max_estimated_tokens = 1500
read_max_estimated_tokens = 4000
max_estimated_tokens = 10000
max_return_bytes = 65536
allow_cross_project = false

[telemetry]
capture_query_text = false
capture_raw_feedback_text = false
external_telemetry = false

[encoding]
enabled = false
provider = "none"
# Set to an exact approved model ID or verified alias only after approval.
model = "haiku"

[consolidation]
enabled = false
require_review = true

[provider]
# none | mock | claude_cli. claude_cli additionally requires route_approved = true.
kind = "none"
route_approved = false

[budget]
automation_enabled = false
timezone = "Asia/Tokyo"
# Allowances are set with `ccmem budget set`. Missing allowance = blocked, not infinite.

[dashboard]
listen_host = "127.0.0.1"
idle_timeout_minutes = 15

[export]
default_profile = "safe_metadata"
allow_query_text = false
allow_raw = false

[evaluation]
# Task evaluation calls a provider only when enabled = true AND provider/budget gates pass.
enabled = false
live_model_enabled = false
require_review_for_activation = true
model = "haiku"
max_cases = 30
max_output_tokens = 400
max_total_input_tokens = 0
retrieval_token_budget = 3000
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_toml_parses_and_is_safe() {
        let c: Config = toml::from_str(DEFAULT_CONFIG_TOML).unwrap();
        c.validate().unwrap();
        assert!(!c.encoding.enabled);
        assert!(!c.budget.automation_enabled);
        assert_eq!(c.provider.kind, "none");
        assert_eq!(c.collector.reconciliation_interval_hours, 3);
    }

    #[test]
    fn unknown_keys_fail() {
        assert!(toml::from_str::<Config>("schema_version = 1\nbogus = 1\n").is_err());
    }

    #[test]
    fn non_loopback_rejected() {
        let mut c = Config::default();
        c.dashboard.listen_host = "0.0.0.0".into();
        assert!(c.validate().is_err());
    }
}
