//! Command-line interface: argument parsing, dispatch, JSON envelope and exit codes.

use crate::app::{Ctx, Output};
use crate::error::{Code, code_of};
use crate::registry::{self, Registry};
use crate::retrieval::Correlation;
use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "ccmem", version = crate::util::BUILD_VERSION, about = "Local, project-scoped long-term memory for Claude Code (macOS)")]
pub struct Cli {
    /// Select an enrolled project by id, alias or path (default: current directory).
    #[arg(long, global = true)]
    pub project: Option<String>,
    /// Emit a versioned JSON envelope on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    /// Suppress human-readable output.
    #[arg(long, global = true)]
    pub quiet: bool,
    /// Config file path (default: <home>/config.toml).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    /// Data root (default: $CCMEM_HOME or ~/.local/share/ccmem).
    #[arg(long, global = true)]
    pub home: Option<PathBuf>,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Enroll and initialize one project (idempotent).
    Init(InitArgs),
    /// List, inspect, disable or unregister projects.
    #[command(subcommand)]
    Projects(ProjectsCmd),
    /// Explicit backfill of transcripts older than enrollment.
    Import(ImportArgs),
    /// Incremental reconciliation for enrolled projects.
    Sync(SyncArgs),
    /// Project health summary.
    Status,
    /// Integration diagnostics (read-only).
    Doctor,
    /// Integrity report.
    Verify {
        #[arg(long)]
        full: bool,
    },
    /// Manage CCMEM-owned Claude Code hook entries.
    #[command(subcommand)]
    Hooks(HooksCmd),
    /// Manage the CCMEM-owned user LaunchAgent.
    #[command(subcommand)]
    Scheduler(SchedulerCmd),
    /// Internal Claude Code hook handler (stdin JSON; fail-open).
    #[command(hide = true)]
    Hook,
    /// Scheduled maintenance entry point (sync + housekeeping; gated jobs).
    Maintenance,
    /// Bounded current derived context.
    Context(ContextArgs),
    /// Ranked lexical search over captured project history.
    Search(SearchCliArgs),
    /// Read bounded evidence for an event.
    Read(ReadCliArgs),
    /// Record an explicit candidate memory with evidence.
    Remember(RememberArgs),
    /// Record feedback on a retrieval trace.
    Feedback(FeedbackArgs),
    /// List topics with derived items.
    Topics,
    /// Aggregated capture/sync/retrieval telemetry (read-only).
    Stats(WindowArgs),
    /// Usage: observed (transcript), estimated (retrieval output), unknown, and background reservations.
    Usage(WindowArgs),
    /// Recent retrieval operations with feedback.
    SearchHistory(SearchHistoryArgs),
    /// Write a machine-readable improvement/retrieval/replay bundle (privacy-filtered).
    Export(ExportCliArgs),
    /// Write a self-contained static HTML report (no scripts, no external assets).
    Report(ReportArgs),
    /// Local read-only dashboard (loopback only, one-time login URL).
    #[cfg(feature = "dashboard")]
    Dashboard(DashboardArgs),
    /// Model budget allowances.
    #[command(subcommand)]
    Budget(BudgetCmd),
    /// Synthetic fixtures for tests/demo (never reads real transcripts).
    #[command(subcommand, hide = true)]
    Fixture(FixtureCmd),
    /// Show configuration with secrets redacted.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Model-job queue (encode/consolidate). Mock provider for tests; real provider gated.
    #[command(subcommand)]
    Jobs(JobsCmd),
    /// Derived memory generations: review, activate, rollback, items/admission scores.
    #[command(subcommand)]
    Memory(MemoryCmd),
    /// Frozen corpus snapshots for replay/evaluation.
    #[command(subcommand)]
    Snapshot(SnapshotCmd),
    /// Validate or seal a versioned evaluation dataset.
    #[command(subcommand)]
    Dataset(DatasetCmd),
    /// Deterministic retrieval replay on a frozen snapshot (no model, no network).
    Replay(ReplayCli),
    /// Compare a baseline run with a candidate run (compatibility, deltas, gates).
    Compare(CompareCli),
    /// Bounded task evaluation harness (blocked unless evaluation + provider + budget allow it).
    Evaluate(EvaluateCli),
    /// Rule-based improvement candidates: propose, review, explicit activate/rollback.
    #[command(subcommand)]
    Candidate(CandidateCmd),
    /// Rebuild the L1 search index from captured events (staged, verified, then switched).
    Rebuild {
        #[arg(long)]
        dry_run: bool,
    },
    /// Irreversibly delete captured L2/L1 data for a session or time range (policy purge).
    Purge {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        before: Option<String>,
        #[arg(long)]
        expired: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Show (dry-run) or perform removal of CCMEM integrations; data is never deleted here.
    Uninstall {
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value = "user")]
        scope: String,
        #[arg(long)]
        settings: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum JobsCmd {
    Status,
    Enqueue {
        #[arg(long = "type", default_value = "encode")]
        job_type: String,
        #[arg(long)]
        session: Option<String>,
    },
    /// Explicit run (requires provider + approval + budget gates; never automatic here).
    Run {
        #[arg(long)]
        job: Option<String>,
        #[arg(long, default_value_t = 1)]
        max_jobs: usize,
    },
    Resolve {
        job_id: String,
        #[arg(long)]
        action: String,
        #[arg(long)]
        reason: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum MemoryCmd {
    List,
    Diff {
        generation: String,
    },
    Items {
        #[arg(long)]
        generation: Option<String>,
        #[arg(long)]
        topic: Option<String>,
    },
    Activate {
        generation: String,
        #[arg(long, default_value = "reviewed")]
        reason: String,
    },
    Rollback {
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        reason: String,
    },
    Reject {
        generation: String,
        #[arg(long)]
        reason: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum SnapshotCmd {
    Create {
        #[arg(long)]
        note: Option<String>,
    },
    List,
    Show {
        snapshot: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum DatasetCmd {
    /// Static + corpus validation (labels, splits, cutoff, availability, leakage).
    Validate {
        #[arg(long)]
        dataset: PathBuf,
        /// Validate labels against this snapshot (default: current corpus).
        #[arg(long)]
        snapshot: Option<String>,
    },
    /// Write the cases digest into manifest.json (immutable afterwards).
    Seal {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args, Debug)]
pub struct ReplayCli {
    #[arg(long)]
    pub dataset: PathBuf,
    #[arg(long)]
    pub snapshot: String,
    #[arg(long, default_value = "hybrid-v1")]
    pub strategy: String,
    #[arg(long, default_value_t = 5)]
    pub k: usize,
    /// Latency samples per case (rankings come from the first).
    #[arg(long, default_value_t = 1)]
    pub repeat: usize,
    #[arg(long)]
    pub out: PathBuf,
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct CompareCli {
    #[arg(long)]
    pub baseline: PathBuf,
    #[arg(long)]
    pub candidate: PathBuf,
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Produce a clearly labelled report even when runs are not comparable.
    #[arg(long)]
    pub allow_incompatible: bool,
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct EvaluateCli {
    #[arg(long)]
    pub dataset: PathBuf,
    #[arg(long)]
    pub snapshot: String,
    /// none | raw_fts | layered
    #[arg(long, default_value = "layered")]
    pub mode: String,
    #[arg(long)]
    pub out: Option<PathBuf>,
    #[arg(long, default_value_t = 5)]
    pub k: usize,
    #[arg(long, default_value = "hybrid-v1")]
    pub strategy: String,
    #[arg(long)]
    pub max_cases: Option<usize>,
    /// Plan only: estimate cases/tokens and report gates; never calls a provider.
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand, Debug)]
pub enum CandidateCmd {
    Propose {
        /// Compare output directory (compare.json) to turn a replay win into a setting candidate.
        #[arg(long)]
        from_compare: Option<PathBuf>,
        #[arg(long, default_value_t = 3)]
        min_repeats: i64,
    },
    List,
    Show {
        candidate: String,
    },
    Activate {
        candidate: String,
        #[arg(long)]
        reason: String,
    },
    Reject {
        candidate: String,
        #[arg(long)]
        reason: String,
    },
    Rollback {
        candidate: String,
        #[arg(long)]
        reason: String,
    },
}

#[derive(Args, Debug)]
pub struct InitArgs {
    #[arg(long = "path", alias = "project-path")]
    pub path: Option<PathBuf>,
    #[arg(long)]
    pub store: Option<PathBuf>,
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long, default_value_t = 90)]
    pub retention_days: u32,
    #[arg(long)]
    pub project_local: bool,
    #[arg(long)]
    pub add_git_exclude: bool,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Subcommand, Debug)]
pub enum ProjectsCmd {
    List,
    Show,
    Disable,
    Enable,
    /// Change per-project data-handling policy (explicit, recorded in the change log).
    Policy {
        /// Allow `export --profile replay --include-query-text` (config export.allow_query_text must also be true).
        #[arg(long)]
        allow_query_text_export: Option<bool>,
        /// Allow `read --raw`.
        #[arg(long)]
        allow_raw_read: Option<bool>,
    },
    /// Unregister (captured data is preserved; see `purge`).
    Remove {
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args, Debug)]
pub struct ImportArgs {
    #[arg(long, conflicts_with = "all")]
    pub since: Option<String>,
    #[arg(long)]
    pub all: bool,
    /// Apply the import (default: preview only).
    #[arg(long)]
    pub yes: bool,
}

#[derive(Args, Debug)]
pub struct SyncArgs {
    #[arg(long)]
    pub all: bool,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub budget_ms: Option<u64>,
}

#[derive(Subcommand, Debug)]
pub enum HooksCmd {
    Install(HookInstallArgs),
    Uninstall(HookInstallArgs),
    Status,
}

#[derive(Args, Debug)]
pub struct HookInstallArgs {
    #[arg(long, default_value = "user")]
    pub scope: String,
    #[arg(long)]
    pub settings: Option<PathBuf>,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Subcommand, Debug)]
pub enum SchedulerCmd {
    Install {
        #[arg(long)]
        dry_run: bool,
        /// Write the plist but do not call launchctl.
        #[arg(long)]
        no_load: bool,
    },
    Uninstall {
        #[arg(long)]
        dry_run: bool,
    },
    Status,
}

#[derive(Args, Debug)]
pub struct ContextArgs {
    #[arg(long)]
    pub topic: Option<String>,
    #[arg(long)]
    pub max_tokens: Option<u64>,
    #[arg(long)]
    pub trace: Option<String>,
    #[arg(long)]
    pub actor: Option<String>,
}

#[derive(Args, Debug)]
pub struct SearchCliArgs {
    pub query: String,
    #[arg(long)]
    pub limit: Option<usize>,
    #[arg(long)]
    pub max_tokens: Option<u64>,
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long)]
    pub until: Option<String>,
    #[arg(long = "type")]
    pub kinds: Vec<String>,
    #[arg(long)]
    pub topic: Option<String>,
    #[arg(long)]
    pub strategy: Option<String>,
    #[arg(long)]
    pub no_sync: bool,
    #[arg(long)]
    pub include_internal: bool,
    #[arg(long)]
    pub trace: Option<String>,
    #[arg(long)]
    pub actor: Option<String>,
}

#[derive(Args, Debug)]
pub struct ReadCliArgs {
    #[arg(long)]
    pub event: String,
    #[arg(long)]
    pub session: Option<String>,
    #[arg(long)]
    pub around: Option<usize>,
    #[arg(long)]
    pub max_tokens: Option<u64>,
    #[arg(long)]
    pub cursor: Option<String>,
    #[arg(long)]
    pub raw: bool,
    #[arg(long)]
    pub trace: Option<String>,
    #[arg(long)]
    pub actor: Option<String>,
}

#[derive(Args, Debug)]
pub struct RememberArgs {
    #[arg(long)]
    pub text: String,
    #[arg(long = "source")]
    pub sources: Vec<String>,
    #[arg(long)]
    pub topic: Option<String>,
    #[arg(long, default_value = "fact")]
    pub kind: String,
    #[arg(long)]
    pub actor: Option<String>,
}

#[derive(Args, Debug)]
pub struct FeedbackArgs {
    #[arg(long)]
    pub trace: String,
    #[arg(long, value_parser = ["useful", "not-useful", "incorrect"])]
    pub rating: String,
    #[arg(long)]
    pub reason: Option<String>,
    #[arg(long)]
    pub category: Option<String>,
    #[arg(long)]
    pub actor: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum BudgetCmd {
    Status,
    Set {
        /// "global" or "project" (uses the selected project).
        #[arg(long, default_value = "global")]
        scope: String,
        #[arg(long, default_value = "monthly", value_parser = ["daily", "monthly"])]
        period: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        input_tokens: i64,
        #[arg(long)]
        output_tokens: i64,
        #[arg(long)]
        cache_read_tokens: Option<i64>,
        #[arg(long)]
        cache_write_tokens: Option<i64>,
        #[arg(long)]
        max_jobs: Option<i64>,
        /// Free-text basis (e.g. "approved by X on DATE").
        #[arg(long)]
        basis: String,
    },
    Pause {
        #[arg(long, default_value = "global")]
        scope: String,
    },
    Resume {
        #[arg(long, default_value = "global")]
        scope: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum FixtureCmd {
    Generate {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "2026-10-01T09:00:00Z")]
        base_time: String,
        /// Also write the Phase 4 evaluation sessions (datasets/synthetic-v1).
        #[arg(long)]
        eval: bool,
    },
    Append {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        session: String,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long)]
        base_time: String,
        #[arg(long = "text")]
        texts: Vec<String>,
    },
    Bulk {
        #[arg(long)]
        claude_dir: PathBuf,
        #[arg(long)]
        project_root: PathBuf,
        #[arg(long, default_value_t = 100)]
        sessions: usize,
        #[arg(long, default_value_t = 100)]
        records: usize,
        #[arg(long, default_value = "2026-10-01T09:00:00Z")]
        base_time: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    Show {
        #[arg(long, default_value_t = true)]
        safe: bool,
    },
}

fn corr(trace: Option<String>, actor: Option<String>) -> Correlation {
    Correlation::detect(trace, actor)
}

fn project_of(ctx: &Ctx) -> Result<(Registry, registry::Project)> {
    let reg = Registry::open(ctx, false)?;
    let p = registry::select_project(ctx, &reg)?;
    Ok((reg, p))
}

fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn dispatch(ctx: &Ctx, cmd: Cmd) -> Result<Output> {
    use crate::*;
    Ok(match cmd {
        Cmd::Init(a) => {
            let Some(store) = a.store else {
                crate::bail_code!(Code::Usage, "--store PATH is required (prefer a private path outside the project, e.g. ~/.local/share/ccmem/projects/<name>)");
            };
            let path = match a.path.or_else(|| ctx.project_arg.as_ref().map(PathBuf::from)) {
                Some(p) => p,
                None => std::env::current_dir()?,
            };
            let r = registry::enroll(
                ctx,
                &registry::EnrollRequest {
                    project: path,
                    store,
                    name: a.name,
                    retention_days: a.retention_days,
                    project_local: a.project_local,
                    add_git_exclude: a.add_git_exclude,
                    dry_run: a.dry_run,
                },
            )?;
            let human = format!(
                "{} project {} ({})\n  root:  {}\n  store: {}\n  enrolled_at: {}\n{}\nNext: `ccmem doctor`, then review `ccmem hooks install --dry-run`.",
                if r.dry_run {
                    "Would enroll"
                } else if r.created {
                    "Enrolled"
                } else {
                    "Already enrolled"
                },
                r.alias,
                r.project_id,
                r.root,
                r.store,
                r.enrolled_at,
                r.notes.iter().map(|n| format!("  note: {n}")).collect::<Vec<_>>().join("\n")
            );
            Output::new(&r, human)
        }
        Cmd::Projects(pc) => match pc {
            ProjectsCmd::List => {
                let reg = Registry::open(ctx, false)?;
                let list = reg.list()?;
                let human = if list.is_empty() {
                    "No enrolled projects.".to_string()
                } else {
                    list.iter().map(|p| format!("{}  {}  [{}]  {}", p.alias, p.project_id, p.state, p.root.display())).collect::<Vec<_>>().join("\n")
                };
                Output::new(&list, human)
            }
            ProjectsCmd::Show => {
                let (_, p) = project_of(ctx)?;
                Output::json_only(&p)
            }
            ProjectsCmd::Disable | ProjectsCmd::Enable => {
                let reg = Registry::open(ctx, false)?;
                let p = registry::select_project(ctx, &reg)?;
                let st = if matches!(pc, ProjectsCmd::Disable) { "disabled" } else { "active" };
                reg.set_state(&p.project_id, st)?;
                Output::new(&json!({"project_id": p.project_id, "state": st}), format!("{} is now {st}", p.alias))
            }
            ProjectsCmd::Policy { allow_query_text_export, allow_raw_read } => {
                let reg = Registry::open(ctx, false)?;
                let p = registry::select_project(ctx, &reg)?;
                let prior = p.policy.clone();
                let mut np = p.policy.clone();
                if let Some(b) = allow_query_text_export {
                    np.allow_query_text_export = b;
                }
                if let Some(b) = allow_raw_read {
                    np.allow_raw_read = b;
                }
                reg.set_policy(&p.project_id, &np)?;
                let db = crate::store::ProjectDb::open(&p, 2000)?;
                crate::store::record_change(
                    &db.conn,
                    "policy",
                    &p.project_id,
                    Some(&json!({"allow_query_text_export": prior.allow_query_text_export, "allow_raw_read": prior.allow_raw_read}).to_string()),
                    Some(&json!({"allow_query_text_export": np.allow_query_text_export, "allow_raw_read": np.allow_raw_read}).to_string()),
                    "projects policy",
                    "human",
                    None,
                )?;
                Output::new(&json!({"project_id": p.project_id, "policy": np}), format!("policy updated for {}", p.alias))
            }
            ProjectsCmd::Remove { yes } => {
                let reg = Registry::open(ctx, false)?;
                let p = registry::select_project(ctx, &reg)?;
                let plan = json!({"project_id": p.project_id, "unregister": true, "data_preserved_at": p.store, "note": "Captured data is NOT deleted; use `ccmem purge` to delete it."});
                if !yes {
                    return Err(crate::error::app_err(Code::ConfirmationRequired, format!("would unregister {} (data preserved). Re-run with --yes", p.alias)));
                }
                reg.unregister(&p.project_id)?;
                Output::new(&plan, format!("Unregistered {} (data preserved at {}).", p.alias, p.store.display()))
            }
        },
        Cmd::Import(a) => {
            let since = match (a.since, a.all) {
                (Some(s), false) => s,
                (None, true) => "all".to_string(),
                _ => crate::bail_code!(Code::Usage, "specify --since DATE or --all"),
            };
            let (reg, p) = project_of(ctx)?;
            let r = collector::import(ctx, &reg, &p, &since, a.yes)?;
            let human = format!(
                "{} {} records ({} bytes) from {} sources since {}.{}",
                if r.applied { "Imported" } else { "Would import" },
                if r.applied { r.captured_records } else { r.candidate_records },
                r.candidate_bytes,
                r.sources,
                r.since,
                if r.applied { "" } else { " Re-run with --yes to apply." }
            );
            Output::new(&r, human)
        }
        Cmd::Sync(a) => {
            let reg = Registry::open(ctx, false)?;
            let projects = if a.all { reg.list()?.into_iter().filter(|p| p.enabled()).collect::<Vec<_>>() } else { vec![registry::select_project(ctx, &reg)?] };
            let mut reports = Vec::new();
            for p in &projects {
                let r = collector::sync_project(
                    ctx,
                    &reg,
                    p,
                    &collector::SyncOpts { trigger: "manual", budget: a.budget_ms.map(std::time::Duration::from_millis), discover: true, scoped_discovery: false, dry_run: a.dry_run },
                )?;
                reports.push(r);
            }
            let human = reports.iter().map(|r| format!("{}: {} (new_records={} sources={})", r.project_alias, r.freshness, r.records_captured, r.sources_known)).collect::<Vec<_>>().join("\n");
            Output::new(&reports, if human.is_empty() { "No enabled projects.".into() } else { human })
        }
        Cmd::Status => {
            let (_, p) = project_of(ctx)?;
            let v = ops::status(ctx, &p)?;
            Output::new(&v, pretty(&v))
        }
        Cmd::Doctor => {
            let v = ops::doctor(ctx)?;
            let human = v["checks"]
                .as_array()
                .map(|a| a.iter().map(|c| format!("[{}] {}: {}", c["level"].as_str().unwrap_or("?"), c["check"].as_str().unwrap_or("?"), c["detail"])).collect::<Vec<_>>().join("\n"))
                .unwrap_or_else(|| pretty(&v));
            Output::new(&v, human)
        }
        Cmd::Verify { full } => {
            let (_, p) = project_of(ctx)?;
            let v = ops::verify(&p, full)?;
            if v["ok"] == false {
                println_maybe(ctx, &v);
                crate::bail_code!(Code::Integrity, "verification found problems (see report)");
            }
            Output::new(&v, pretty(&v))
        }
        Cmd::Hooks(h) => match h {
            HooksCmd::Install(a) => {
                let p = if a.scope == "project" { Some(project_of(ctx)?.1) } else { None };
                let plan = hooks::install(ctx, &a.scope, p.as_ref(), a.settings.as_deref(), a.dry_run)?;
                Output::json_only(&plan)
            }
            HooksCmd::Uninstall(a) => {
                let p = if a.scope == "project" { Some(project_of(ctx)?.1) } else { None };
                let plan = hooks::uninstall(ctx, &a.scope, p.as_ref(), a.settings.as_deref(), a.dry_run)?;
                Output::json_only(&plan)
            }
            HooksCmd::Status => Output::json_only(&hooks::status(ctx)?),
        },
        Cmd::Scheduler(s) => match s {
            SchedulerCmd::Install { dry_run, no_load } => Output::json_only(&scheduler::install(ctx, dry_run, !no_load)?),
            SchedulerCmd::Uninstall { dry_run } => Output::json_only(&scheduler::uninstall(ctx, dry_run)?),
            SchedulerCmd::Status => Output::json_only(&scheduler::status(ctx)?),
        },
        Cmd::Hook => unreachable!("handled before dispatch"),
        Cmd::Maintenance => Output::json_only(&ops::maintenance(ctx)?),
        Cmd::Context(a) => {
            let (_, p) = project_of(ctx)?;
            let r = context::context(ctx, &p, a.topic, a.max_tokens, corr(a.trace, a.actor))?;
            let human = r.text.clone();
            Output::new(&r, human)
        }
        Cmd::Search(a) => {
            let (reg, p) = project_of(ctx)?;
            let r = retrieval::search(
                ctx,
                &reg,
                &p,
                retrieval::SearchArgs {
                    query: a.query,
                    limit: a.limit,
                    max_tokens: a.max_tokens,
                    since: a.since,
                    until: a.until,
                    kinds: a.kinds,
                    topic: a.topic,
                    strategy: a.strategy,
                    no_sync: a.no_sync,
                    include_internal: a.include_internal,
                    corr: corr(a.trace, a.actor),
                },
            )?;
            let mut human = format!("trace {}  freshness={}  hits={}/{}\n", r.trace_id, r.freshness, r.hits.len(), r.total_candidates);
            for h in &r.hits {
                human.push_str(&format!(
                    "{}. {} [{}{}] {}\n   {}\n",
                    h.rank,
                    h.event_id.as_deref().or(h.summary_id.as_deref()).unwrap_or("-"),
                    h.kind,
                    h.role.as_deref().map(|r| format!("/{r}")).unwrap_or_default(),
                    h.timestamp.as_deref().unwrap_or(""),
                    h.snippet.replace('\n', " ")
                ));
            }
            if !r.next_step.is_empty() {
                human.push_str(&format!("next: {}\n", r.next_step));
            }
            Output::new(&r, human)
        }
        Cmd::Read(a) => {
            let (_, p) = project_of(ctx)?;
            let r = retrieval::read(
                ctx,
                &p,
                retrieval::ReadArgs { event_id: a.event, session_id: a.session, around: a.around, max_tokens: a.max_tokens, cursor: a.cursor, raw: a.raw, corr: corr(a.trace, a.actor) },
            )?;
            Output::json_only(&r)
        }
        Cmd::Remember(a) => {
            let (_, p) = project_of(ctx)?;
            let actor = corr(None, a.actor).actor;
            let r = context::remember(&p, &a.text, &a.sources, a.topic.as_deref(), &a.kind, &actor)?;
            Output::json_only(&r)
        }
        Cmd::Feedback(a) => {
            let (_, p) = project_of(ctx)?;
            let actor = corr(None, a.actor).actor;
            let r = context::feedback(ctx, &p, &a.trace, &a.rating, a.reason.as_deref(), a.category.as_deref(), &actor)?;
            Output::json_only(&r)
        }
        Cmd::Stats(w) => {
            let (_, p) = project_of(ctx)?;
            let v = analytics::stats(ctx, &p, &analytics::Window::parse(w.since.as_deref(), w.until.as_deref())?)?;
            Output::json_only(&v)
        }
        Cmd::Usage(w) => {
            let (_, p) = project_of(ctx)?;
            let v = analytics::usage(ctx, &p, &analytics::Window::parse(w.since.as_deref(), w.until.as_deref())?)?;
            Output::json_only(&v)
        }
        Cmd::Export(a) => {
            let (_, p) = project_of(ctx)?;
            let v = export::export(
                ctx,
                &p,
                &export::ExportArgs {
                    profile: a.profile.clone(),
                    out: a.out.clone(),
                    days: a.days,
                    since: a.since.clone(),
                    until: a.until.clone(),
                    format: a.format.clone(),
                    include_query_text: a.include_query_text,
                    dry_run: a.dry_run,
                    yes: a.yes,
                },
            )?;
            let human = format!("export {}: {}", if a.dry_run { "dry-run" } else { "written" }, v["out"].as_str().unwrap_or(""));
            Output::new(&v, human)
        }
        Cmd::Report(a) => {
            let (_, p) = project_of(ctx)?;
            let w = export::window_days(a.days, a.since.as_deref(), a.until.as_deref())?;
            let v = report::write(ctx, &p, &w, &a.out, a.force)?;
            let human = format!("report written: {}", v["out"].as_str().unwrap_or(""));
            Output::new(&v, human)
        }
        #[cfg(feature = "dashboard")]
        Cmd::Dashboard(a) => {
            let v = dashboard::run(ctx, &dashboard::DashArgs { port: a.port, no_open: a.no_open, idle_timeout_secs: a.idle_timeout_secs })?;
            Output::json_only(&v)
        }
        Cmd::SearchHistory(a) => {
            let (_, p) = project_of(ctx)?;
            if a.limit == 0 || a.limit > 500 {
                crate::bail_code!(Code::Usage, "--limit must be 1..=500");
            }
            let v = analytics::search_history(&p, &analytics::Window::parse(a.window.since.as_deref(), a.window.until.as_deref())?, a.limit, a.command.as_deref())?;
            let human = v["ops"]
                .as_array()
                .map(|o| {
                    o.iter()
                        .map(|x| {
                            format!(
                                "{} {} {} results={} {}",
                                x["ts"].as_str().unwrap_or(""),
                                x["command"].as_str().unwrap_or(""),
                                x["query_text"].as_str().unwrap_or("-"),
                                x["result_count"],
                                x["trace_id"].as_str().unwrap_or("")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            Output::new(&v, human)
        }
        Cmd::Topics => {
            let (_, p) = project_of(ctx)?;
            let db = store::ProjectDb::open_read_only(&p)?;
            let g = db.active_generation()?;
            let t = context::list_topics(&db.conn, &g)?;
            Output::new(&t, t.join("\n"))
        }
        Cmd::Budget(b) => match b {
            BudgetCmd::Status => Output::json_only(&budget::status(ctx)?),
            BudgetCmd::Set { scope, period, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, max_jobs, basis } => {
                let scope = if scope == "global" { scope } else { project_of(ctx)?.1.project_id };
                Output::json_only(&budget::set(
                    ctx,
                    &budget::SetArgs { scope, period, model, input: input_tokens, output: output_tokens, cache_read: cache_read_tokens, cache_write: cache_write_tokens, max_jobs, basis },
                )?)
            }
            BudgetCmd::Pause { ref scope } | BudgetCmd::Resume { ref scope } => {
                let paused = matches!(b, BudgetCmd::Pause { .. });
                let scope = scope.clone();
                let scope = if scope == "global" { scope } else { project_of(ctx)?.1.project_id };
                Output::json_only(&budget::pause(ctx, &scope, paused)?)
            }
        },
        Cmd::Fixture(f) => match f {
            FixtureCmd::Generate { out, base_time, eval } => {
                let mut set = fixtures::generate(&out, &base_time)?;
                if eval {
                    let extra = fixtures::generate_eval(&set, &base_time)?;
                    set.files.extend(extra);
                    set.sessions.extend(["sess-e1", "sess-e2", "sess-e3", "sess-e4", "sess-e6", "sess-e5", "sess-b2"].map(String::from));
                }
                Output::json_only(&set)
            }
            FixtureCmd::Append { file, session, cwd, base_time, texts } => {
                let t: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
                fixtures::append(&file, &session, &cwd, &base_time, &t)?;
                Output::json_only(&json!({"appended": t.len()}))
            }
            FixtureCmd::Bulk { claude_dir, project_root, sessions, records, base_time } => {
                let b = fixtures::generate_bulk(&claude_dir, &project_root, sessions, records, &base_time)?;
                Output::json_only(&json!({"sessions": sessions, "records_per_session": records, "bytes": b}))
            }
        },
        Cmd::Config(ConfigCmd::Show { .. }) => Output::json_only(&ctx.config.safe_json()),
        Cmd::Jobs(j) => {
            let (_, p) = project_of(ctx)?;
            let actor = corr(None, None).actor;
            match j {
                JobsCmd::Status => Output::json_only(&jobs::status(ctx, &p)?),
                JobsCmd::Enqueue { job_type, session } => match job_type.as_str() {
                    "encode" => Output::json_only(&jobs::enqueue_encode(ctx, &p, true, session.as_deref())?),
                    "consolidate" => Output::json_only(&jobs::enqueue_consolidate(ctx, &p, true)?),
                    _ => crate::bail_code!(Code::Usage, "--type must be encode|consolidate"),
                },
                JobsCmd::Run { job, max_jobs } => Output::json_only(&jobs::run(ctx, &p, &jobs::RunOpts { scheduled: false, max_jobs: max_jobs.clamp(1, 10), job_id: job.as_deref() })?),
                JobsCmd::Resolve { job_id, action, reason } => Output::json_only(&jobs::resolve(&p, &job_id, &action, &reason, &actor)?),
            }
        }
        Cmd::Memory(m) => {
            let (_, p) = project_of(ctx)?;
            let actor = corr(None, None).actor;
            match m {
                MemoryCmd::List => Output::json_only(&memory::list(&p)?),
                MemoryCmd::Diff { generation } => Output::json_only(&memory::diff(&p, &generation)?),
                MemoryCmd::Items { generation, topic } => Output::json_only(&memory::items(&p, generation.as_deref(), topic.as_deref())?),
                MemoryCmd::Activate { generation, reason } => Output::json_only(&memory::activate(ctx, &p, &generation, &actor, &reason)?),
                MemoryCmd::Rollback { to, reason } => Output::json_only(&memory::rollback(ctx, &p, to.as_deref(), &actor, &reason)?),
                MemoryCmd::Reject { generation, reason } => Output::json_only(&memory::reject(&p, &generation, &actor, &reason)?),
            }
        }
        Cmd::Snapshot(sc) => {
            let (_, p) = project_of(ctx)?;
            match sc {
                SnapshotCmd::Create { note } => {
                    let v = replay::snapshot_create(ctx, &p, note.as_deref(), &corr(None, None).actor)?;
                    let h = format!("{} snapshot {}", if v["created"] == true { "Created" } else { "Existing" }, v["snapshot"]["snapshot_id"].as_str().unwrap_or(""));
                    Output::new(&v, h)
                }
                SnapshotCmd::List => Output::json_only(&replay::snapshot_list(&p)?),
                SnapshotCmd::Show { snapshot } => Output::json_only(&replay::snapshot_show(&p, &snapshot)?),
            }
        }
        Cmd::Dataset(dc) => match dc {
            DatasetCmd::Validate { dataset: path, snapshot } => {
                let ds = dataset::load(&path)?;
                let v = match project_of(ctx) {
                    Ok((_, p)) => {
                        let db = store::ProjectDb::open_read_only(&p)?;
                        let (cutoff, label) = match &snapshot {
                            Some(s) => (replay::verify_snapshot(&db.conn, s)?.cutoff_rowid, format!("snapshot {s}")),
                            None => (db.conn.query_row("SELECT coalesce(max(id),0) FROM events", [], |r| r.get(0))?, "current corpus (no snapshot)".to_string()),
                        };
                        dataset::validate(Some((&db.conn, cutoff, &label)), &ds)?
                    }
                    Err(_) if snapshot.is_none() => dataset::validate(None, &ds)?,
                    Err(e) => return Err(e),
                };
                let valid = v["valid"] == true;
                let human = format!(
                    "{}: {} cases, {} problems, {} warnings",
                    if valid { "VALID" } else { "INVALID" },
                    v["cases"],
                    v["problems"].as_array().map(|a| a.len()).unwrap_or(0),
                    v["warnings"].as_array().map(|a| a.len()).unwrap_or(0)
                );
                if !valid {
                    let msg = format!("dataset invalid: {}", serde_json::to_string(&v["problems"]).unwrap_or_default());
                    return Err(crate::error::app_err(Code::Usage, crate::util::truncate_utf8(&msg, 4000).to_string()));
                }
                Output::new(&v, human)
            }
            DatasetCmd::Seal { dataset: path, force } => Output::json_only(&dataset::seal(&path, force)?),
        },
        Cmd::Replay(a) => {
            let (_, p) = project_of(ctx)?;
            let v = replay::replay(ctx, &p, &replay::ReplayArgs { dataset: a.dataset, snapshot: a.snapshot, strategy: a.strategy, k: a.k, repeat: a.repeat, out: a.out, force: a.force })?;
            let o = &v["overall"];
            let h = format!(
                "replay {} ({}, k={}): hit@k={} recall@k={} mrr@k={} → {}",
                v["run_id"].as_str().unwrap_or(""),
                v["strategy"].as_str().unwrap_or(""),
                v["k"],
                o["hit_at_k"]["value"],
                o["recall_at_k"]["value"],
                o["mrr_at_k"]["value"],
                v["out"].as_str().unwrap_or("")
            );
            Output::new(&v, h)
        }
        Cmd::Compare(a) => {
            let v = compare::compare(ctx, &a.baseline, &a.candidate, a.out.as_deref(), a.allow_incompatible, a.force)?;
            let h = format!(
                "{}: wins={} regressions={} same={}; gates_all_passed={}; verdict=review_required",
                v["label"].as_str().unwrap_or(""),
                v["cases"]["wins"],
                v["cases"]["regressions"],
                v["cases"]["same"],
                v["gates_all_passed"]
            );
            Output::new(&v, h)
        }
        Cmd::Evaluate(a) => {
            let (_, p) = project_of(ctx)?;
            let v = evaluate::evaluate(
                ctx,
                &p,
                &evaluate::EvalArgs { dataset: a.dataset, snapshot: a.snapshot, mode: a.mode, out: a.out, k: a.k, strategy: a.strategy, max_cases: a.max_cases, dry_run: a.dry_run, force: a.force },
            )?;
            Output::json_only(&v)
        }
        Cmd::Candidate(cc) => {
            let (_, p) = project_of(ctx)?;
            let actor = corr(None, None).actor;
            match cc {
                CandidateCmd::Propose { from_compare, min_repeats } => Output::json_only(&candidate::propose(ctx, &p, from_compare.as_deref(), min_repeats.max(2), &actor)?),
                CandidateCmd::List => Output::json_only(&candidate::list(&p)?),
                CandidateCmd::Show { candidate: id } => Output::json_only(&candidate::show(&p, &id)?),
                CandidateCmd::Activate { candidate: id, reason } => Output::json_only(&candidate::activate(ctx, &p, &id, &reason, &actor)?),
                CandidateCmd::Reject { candidate: id, reason } => Output::json_only(&candidate::reject(&p, &id, &reason, &actor)?),
                CandidateCmd::Rollback { candidate: id, reason } => Output::json_only(&candidate::rollback(ctx, &p, &id, &reason, &actor)?),
            }
        }
        Cmd::Rebuild { dry_run } => {
            let (_, p) = project_of(ctx)?;
            Output::json_only(&memory::rebuild_index(ctx, &p, dry_run, &corr(None, None).actor)?)
        }
        Cmd::Purge { session, before, expired, dry_run, yes } => {
            let (_, p) = project_of(ctx)?;
            let actor = corr(None, None).actor;
            Output::json_only(&memory::purge(ctx, &p, &memory::PurgeArgs { session: session.as_deref(), before: before.as_deref(), expired, dry_run, yes, actor: &actor })?)
        }
        Cmd::Uninstall { dry_run, scope, settings } => {
            let reg = Registry::open(ctx, false)?;
            let projects = reg.list()?;
            let mut hook_plans = Vec::new();
            let scopes: Vec<&str> = if scope == "all" { vec!["user", "project", "local"] } else { vec![scope.as_str()] };
            for sc in scopes {
                if sc == "user" {
                    hook_plans.push(serde_json::to_value(hooks::uninstall(ctx, sc, None, settings.as_deref(), dry_run)?)?);
                } else {
                    for p in &projects {
                        hook_plans.push(serde_json::to_value(hooks::uninstall(ctx, sc, Some(p), settings.as_deref(), dry_run)?)?);
                    }
                }
            }
            let sched = scheduler::uninstall(ctx, dry_run)?;
            let data: Vec<_> = projects.iter().map(|p| json!({"project": p.alias, "store": p.store})).collect();
            Output::json_only(&json!({
                "dry_run": dry_run, "hooks": hook_plans, "scheduler": sched, "data_preserved": data, "global_root": ctx.root,
                "note": "Captured data, registry and budget ledger are not deleted by uninstall. Use `ccmem purge` / `ccmem projects remove` and delete the store directories explicitly if desired."
            }))
        }
    })
}

fn println_maybe(ctx: &Ctx, v: &serde_json::Value) {
    if !ctx.json && !ctx.quiet {
        eprintln!("{}", pretty(v));
    }
}

pub fn run() -> i32 {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let code = match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => 0,
                _ => Code::Usage.exit_code(),
            };
            let _ = e.print();
            return code;
        }
    };
    let json_mode = cli.json;
    // The hook handler speaks the Claude hook protocol and must never fail the session.
    if matches!(cli.cmd, Cmd::Hook) {
        let out = match Ctx::new(cli.home.clone(), cli.config.clone(), false, true, None) {
            Ok(ctx) => crate::hooks::handle(&ctx, &mut std::io::stdin()),
            Err(_) => String::new(),
        };
        if !out.is_empty() {
            println!("{out}");
        }
        return 0;
    }
    let ctx = match Ctx::new(cli.home.clone(), cli.config.clone(), cli.json, cli.quiet, cli.project.clone()) {
        Ok(c) => c,
        Err(e) => return report_error(json_mode, &e),
    };
    match dispatch(&ctx, cli.cmd) {
        Ok(out) => {
            if json_mode {
                println!("{}", serde_json::to_string(&json!({"schema_version": 1, "ok": true, "data": out.data})).unwrap_or_default());
            } else if !ctx.quiet && !out.human.is_empty() {
                println!("{}", out.human.trim_end());
            }
            0
        }
        Err(e) => report_error(json_mode, &e),
    }
}

fn report_error(json_mode: bool, e: &anyhow::Error) -> i32 {
    let code = code_of(e);
    let msg = crate::util::sanitize_text(&format!("{e:#}"));
    if json_mode {
        println!("{}", json!({"schema_version": 1, "ok": false, "error": {"code": code, "exit_code": code.exit_code(), "message": msg}}));
    } else {
        eprintln!("ccmem: error [{}]: {msg}", serde_json::to_value(code).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default());
    }
    code.exit_code()
}

#[derive(Args, Debug)]
pub struct WindowArgs {
    /// Inclusive start (RFC3339 or YYYY-MM-DD, UTC).
    #[arg(long)]
    pub since: Option<String>,
    /// Exclusive end (RFC3339 or YYYY-MM-DD, UTC).
    #[arg(long)]
    pub until: Option<String>,
}

#[derive(Args, Debug)]
pub struct ExportCliArgs {
    /// improvement | retrieval | replay
    #[arg(long, default_value = "improvement")]
    pub profile: String,
    /// New output path (must not exist; outside the CCMEM data root and Claude config dirs).
    #[arg(long)]
    pub out: PathBuf,
    #[arg(long, conflicts_with_all = ["since", "until"])]
    pub days: Option<u32>,
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long)]
    pub until: Option<String>,
    /// Only `jsonl` (retrieval profile).
    #[arg(long)]
    pub format: Option<String>,
    /// Replay profile only; requires config and project policy approval.
    #[arg(long)]
    pub include_query_text: bool,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub yes: bool,
}

#[derive(Args, Debug)]
pub struct ReportArgs {
    #[arg(long)]
    pub out: PathBuf,
    #[arg(long, conflicts_with_all = ["since", "until"])]
    pub days: Option<u32>,
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long)]
    pub until: Option<String>,
    /// Replace an existing regular file.
    #[arg(long)]
    pub force: bool,
}

#[cfg(feature = "dashboard")]
#[derive(Args, Debug)]
pub struct DashboardArgs {
    /// 0 = pick a free port.
    #[arg(long, default_value_t = 0)]
    pub port: u16,
    #[arg(long)]
    pub no_open: bool,
    /// Override the idle timeout (tests).
    #[arg(long, hide = true)]
    pub idle_timeout_secs: Option<u64>,
}

#[derive(Args, Debug)]
pub struct SearchHistoryArgs {
    #[command(flatten)]
    pub window: WindowArgs,
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
    /// Filter by command (search|read|context|remember).
    #[arg(long)]
    pub command: Option<String>,
}
