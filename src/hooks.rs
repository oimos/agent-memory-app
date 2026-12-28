//! Claude Code command-hook handler (fail-open, no LLM, bounded) and the settings.json
//! installer (merge owned entries only, backup, dry-run diff, exact-match uninstall).

use crate::app::Ctx;
use crate::collector::{self, SyncOpts};
use crate::context;
use crate::error::Code;
use crate::registry::{Project, Registry};
use crate::store::ProjectDb;
use crate::util;
use anyhow::{Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const INTERNAL_ENV: &str = "CCMEM_INTERNAL_WORKER";
const MAX_STDIN: u64 = 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
pub struct HookInput {
    pub session_id: Option<String>,
    pub transcript_path: Option<String>,
    pub cwd: Option<String>,
    pub hook_event_name: Option<String>,
    pub source: Option<String>,
    pub prompt_id: Option<String>,
    pub prompt: Option<String>,
    pub last_assistant_message: Option<String>,
    pub reason: Option<String>,
    pub trigger: Option<String>,
    #[serde(flatten)]
    pub _extra: serde_json::Map<String, Value>,
}

fn valid_session_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn log_line(ctx: &Ctx, msg: &str) {
    let dir = ctx.logs_dir();
    if util::create_private_dir(&dir).is_err() {
        return;
    }
    let path = dir.join("hook.log");
    // bounded log: rotate at 256 KiB
    if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join("hook.log.1"));
    }
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path) {
        let _ = writeln!(f, "{} {}", util::now_ts(), util::sanitize_text(msg).replace('\n', " "));
    }
}

/// Entry point for `ccmem hook`. Returns the stdout payload (may be empty). Never errors:
/// failures are logged and the Claude workflow continues (fail-open).
pub fn handle(ctx: &Ctx, stdin: &mut dyn Read) -> String {
    if std::env::var(INTERNAL_ENV).ok().as_deref() == Some("1") {
        return String::new();
    }
    let mut buf = Vec::new();
    if stdin.take(MAX_STDIN).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let input: HookInput = match serde_json::from_slice(&buf) {
        Ok(v) => v,
        Err(_) => {
            log_line(ctx, "hook: invalid JSON input ignored");
            return String::new();
        }
    };
    match handle_inner(ctx, &input) {
        Ok(s) => s,
        Err(e) => {
            log_line(ctx, &format!("hook {}: error class={}", input.hook_event_name.as_deref().unwrap_or("?"), collector::classify_error(&e)));
            String::new()
        }
    }
}

fn resolve(ctx: &Ctx, reg: &Registry, input: &HookInput) -> Result<Option<(Project, bool)>> {
    let sid = input.session_id.as_deref().filter(|s| valid_session_id(s));
    if let Some(s) = sid
        && let Some(pid) = reg.session_pin(s)?
    {
        if let Some(p) = reg.get(&pid)? {
            // Pinned sessions never reroute even when cwd changed.
            let moved = match &input.cwd {
                Some(c) => !util::path_within(&util::canonicalize_lenient(Path::new(c)).unwrap_or_default(), &p.root),
                None => false,
            };
            return Ok(Some((p, moved)));
        }
        return Ok(None);
    }
    let Some(cwd) = &input.cwd else { return Ok(None) };
    let Some(p) = reg.resolve_path(Path::new(cwd))? else { return Ok(None) };
    let _ = ctx;
    Ok(Some((p, false)))
}

fn handle_inner(ctx: &Ctx, input: &HookInput) -> Result<String> {
    if !ctx.registry_path().exists() {
        return Ok(String::new());
    }
    let reg = Registry::open(ctx, false)?;
    let Some((project, cwd_moved)) = resolve(ctx, &reg, input)? else {
        return Ok(String::new()); // not enrolled: immediate no-op
    };
    if !project.enabled() {
        return Ok(String::new());
    }
    let event = input.hook_event_name.clone().unwrap_or_default();
    let sid = input.session_id.clone().filter(|s| valid_session_id(s));
    if let Some(s) = &sid {
        reg.pin_session(s, &project.project_id, "hook")?;
    }
    // Durable dirty marker first (cheap), then the observation, then optional bounded sync.
    let transcript = input.transcript_path.as_deref().and_then(|t| collector::validate_source_path(ctx, Path::new(t)).ok());
    write_dirty(&project, sid.as_deref(), &event, transcript.as_deref())?;
    let db = ProjectDb::open(&project, 300)?;
    if let Some(t) = &transcript {
        collector::register_source(&db, t, sid.as_deref(), "hook")?;
    }
    let (payload, policy) = if ctx.config.collector.capture_hook_content {
        let p = match event.as_str() {
            "UserPromptSubmit" => input.prompt.clone(),
            "Stop" => input.last_assistant_message.clone(),
            _ => None,
        };
        (p.map(|t| util::truncate_utf8(&t, 64 * 1024).to_string()), "content_permitted")
    } else {
        (None, "metadata_only")
    };
    let meta = json!({"source": input.source, "reason": input.reason, "trigger": input.trigger, "cwd_outside_root": cwd_moved});
    db.conn.execute(
        "INSERT INTO hook_observations(observation_id, session_id, prompt_id, hook_name, hook_source, observed_at, payload, payload_policy, linkage, confidence, dedup_key)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            util::new_id("obs"),
            sid,
            input.prompt_id,
            event,
            input.source.as_deref().or(input.reason.as_deref()).or(input.trigger.as_deref()),
            util::now_ts(),
            payload.as_ref().map(|p| json!({"text": p}).to_string()).unwrap_or_else(|| meta.to_string()),
            policy,
            if sid.is_some() { "session_id" } else { "none" },
            if sid.is_some() { "high" } else { "low" },
            input.prompt_id.as_ref().map(|p| format!("{event}|{p}"))
        ],
    )?;
    if let Some(s) = &sid {
        db.conn.execute(
            "INSERT INTO sessions(session_id, adapter, first_seen, last_activity) VALUES (?1,'claude-code-jsonl-v1',?2,?2)
             ON CONFLICT(session_id) DO UPDATE SET last_activity=?2, last_prompt_id=coalesce(?3, sessions.last_prompt_id),
               ended_at=CASE WHEN ?4='SessionEnd' THEN ?2 ELSE sessions.ended_at END,
               state=CASE WHEN ?4='SessionEnd' THEN 'ended' ELSE sessions.state END",
            params![s, util::now_ts(), input.prompt_id, event],
        )?;
    }
    drop(db);
    if ctx.config.collector.sync_on_hooks && event != "UserPromptSubmit" {
        let ms = if event == "SessionEnd" { ctx.config.collector.hook_time_budget_ms.min(400) } else { ctx.config.collector.hook_time_budget_ms };
        let _ = collector::sync_project(ctx, &reg, &project, &SyncOpts { trigger: "hook", budget: Some(Duration::from_millis(ms)), discover: false, scoped_discovery: true, dry_run: false });
    }
    if event == "SessionStart" {
        return session_start_output(ctx, &project, sid.as_deref(), input.source.as_deref().unwrap_or("startup"));
    }
    Ok(String::new()) // PreCompact and all others: stdout stays empty
}

fn write_dirty(project: &Project, sid: Option<&str>, event: &str, transcript: Option<&Path>) -> Result<()> {
    let dir = project.store.join("dirty");
    util::create_private_dir(&dir)?;
    let name = format!("{}-{}.json", sid.unwrap_or("nosession"), util::short_hash(format!("{event}{}", util::now_ts()).as_bytes(), 8));
    let body = json!({"session_id": sid, "event": event, "transcript_path": transcript.map(|p| p.display().to_string()), "at": util::now_ts()});
    util::write_private_atomic(&dir.join(name), body.to_string().as_bytes())
}

fn session_start_output(ctx: &Ctx, project: &Project, sid: Option<&str>, source: &str) -> Result<String> {
    let db = ProjectDb::open(project, 300)?;
    let prior: i64 = match sid {
        Some(s) => db.conn.query_row("SELECT bootstrap_injections FROM sessions WHERE session_id=?1", [s], |r| r.get(0)).unwrap_or(0),
        None => 0,
    };
    // Avoid duplicate long injection on resume; restore the short guide after compaction.
    let mode = match source {
        "compact" => "compact",
        "resume" if prior > 0 => "compact",
        _ => "full",
    };
    let b = context::bootstrap(ctx, &db, mode)?;
    db.conn.execute(
        "INSERT INTO injections(session_id, ts, hook_source, mode, bytes, estimated_tokens, item_count) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![sid, util::now_ts(), source, mode, b.text.len() as i64, b.estimated_tokens as i64, b.items as i64],
    )?;
    if let Some(s) = sid {
        db.conn.execute("UPDATE sessions SET bootstrap_injections=bootstrap_injections+1 WHERE session_id=?1", [s])?;
    }
    Ok(json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": b.text}}).to_string())
}

// ------------------------------------------------------------------ installer

pub const MIN_INTERRUPT_VERSION: (u32, u32, u32) = (2, 1, 335);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InstallState {
    #[serde(default)]
    pub hooks: Vec<OwnedHooks>,
    #[serde(default)]
    pub scheduler: Option<OwnedPlist>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnedHooks {
    pub settings_path: String,
    pub scope: String,
    pub installed_at: String,
    pub backup: Option<String>,
    /// (event, exact group JSON we inserted)
    pub entries: Vec<(String, Value)>,
    pub created_event_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnedPlist {
    pub path: String,
    pub label: String,
    pub sha: String,
    pub installed_at: String,
    /// True only when this tool itself bootstrapped the agent into launchd.
    #[serde(default)]
    pub loaded: bool,
}

pub fn load_state(ctx: &Ctx) -> Result<InstallState> {
    let p = ctx.install_state_path();
    if !p.exists() {
        return Ok(InstallState::default());
    }
    serde_json::from_slice(&std::fs::read(&p)?).context("install-state.json is invalid")
}

pub fn save_state(ctx: &Ctx, st: &InstallState) -> Result<()> {
    ctx.ensure_root()?;
    util::write_private_atomic(&ctx.install_state_path(), serde_json::to_vec_pretty(st)?.as_slice())
}

pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let v = s.split_whitespace().next()?;
    let mut it = v.split('.').map(|p| p.parse::<u32>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// `claude --version` (no model call). Returns None when unavailable.
pub fn claude_version(ctx: &Ctx) -> Option<String> {
    detect_claude(ctx).ok().map(|(_, v)| v)
}

/// Candidate Claude CLI paths for the version probe, in order: the configured provider path
/// (only if set), `claude` on PATH, then the standard install locations. This is a version
/// probe only; it never makes a model call and does not approve a provider route.
pub fn claude_candidates(ctx: &Ctx) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if !ctx.config.provider.claude_path.trim().is_empty()
        && let Ok(p) = util::expand_tilde(&ctx.config.provider.claude_path)
    {
        v.push(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            v.push(d.join("claude"));
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        v.push(home.join(".local/bin/claude"));
        v.push(home.join(".claude/local/claude"));
    }
    v.push(PathBuf::from("/opt/homebrew/bin/claude"));
    v.push(PathBuf::from("/usr/local/bin/claude"));
    let mut seen = std::collections::HashSet::new();
    v.retain(|p| p.is_absolute() && seen.insert(p.clone()));
    v
}

/// Resolve and run `claude --version` with a 5 s timeout. Err carries the reason.
pub fn detect_claude(ctx: &Ctx) -> std::result::Result<(PathBuf, String), String> {
    let mut last = "no claude executable found on PATH or in standard locations".to_string();
    for p in claude_candidates(ctx) {
        if !p.is_file() {
            continue;
        }
        match run_version(&p) {
            Ok(v) => return Ok((std::fs::canonicalize(&p).unwrap_or(p), v)),
            Err(e) => last = format!("{}: {e}", p.display()),
        }
    }
    Err(last)
}

fn run_version(p: &Path) -> std::result::Result<String, String> {
    use std::io::Read;
    let mut ch = std::process::Command::new(p)
        .arg("--version")
        .env(INTERNAL_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match ch.try_wait().map_err(|e| e.to_string())? {
            Some(st) if st.success() => break,
            Some(st) => return Err(format!("exit {st}")),
            None if std::time::Instant::now() > deadline => {
                let _ = ch.kill();
                let _ = ch.wait();
                return Err("timed out after 5 s".into());
            }
            None => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
    let mut out = String::new();
    ch.stdout.take().map(|mut s| s.read_to_string(&mut out));
    let v: String = out.trim().chars().take(80).collect();
    if parse_version(&v).is_none() {
        return Err(format!("unrecognized version output {v:?}"));
    }
    Ok(v)
}

pub fn binary_path() -> Result<PathBuf> {
    let p = std::env::current_exe()?;
    Ok(std::fs::canonicalize(&p).unwrap_or(p))
}

pub fn hook_command(ctx: &Ctx, bin: &Path) -> String {
    let mut c = util::shell_quote(&bin.display().to_string());
    if ctx.root_explicit {
        c.push_str(" --home ");
        c.push_str(&util::shell_quote(&ctx.root.display().to_string()));
    }
    c.push_str(" hook");
    c
}

pub fn planned_entries(ctx: &Ctx, bin: &Path, version: Option<&str>) -> (Vec<(String, Value)>, Vec<String>) {
    let cmd = hook_command(ctx, bin);
    let mut notes = Vec::new();
    let mk = |matcher: Option<&str>, timeout: u64| {
        let mut g = serde_json::Map::new();
        if let Some(m) = matcher {
            g.insert("matcher".into(), json!(m));
        }
        g.insert("hooks".into(), json!([{"type": "command", "command": cmd, "timeout": timeout}]));
        Value::Object(g)
    };
    let mut v = vec![
        ("SessionStart".to_string(), mk(Some("startup|resume|clear|compact"), 10)),
        ("UserPromptSubmit".to_string(), mk(None, 5)),
        ("Stop".to_string(), mk(None, 10)),
        ("StopFailure".to_string(), mk(None, 10)),
        ("PreCompact".to_string(), mk(None, 10)),
        ("SessionEnd".to_string(), mk(None, 2)),
    ];
    match version.and_then(parse_version) {
        Some(ver) if ver >= MIN_INTERRUPT_VERSION => v.push(("Interrupt".to_string(), mk(None, 5))),
        Some(_) => notes.push("Interrupt hook omitted: requires Claude Code >= 2.1.335".to_string()),
        None => notes.push("Interrupt hook omitted: Claude Code version could not be verified".to_string()),
    }
    (v, notes)
}

pub fn settings_path(ctx: &Ctx, scope: &str, project: Option<&Project>, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return util::absolutize(p);
    }
    match scope {
        "user" => {
            let dirs = ctx.config.claude_dirs()?;
            let d = dirs.first().context("no Claude config dir configured")?;
            Ok(d.join("settings.json"))
        }
        "project" => {
            let p = project.context("--scope project requires an enrolled project")?;
            Ok(p.root.join(".claude").join("settings.local.json"))
        }
        _ => crate::bail_code!(Code::Usage, "--scope must be user|project"),
    }
}

fn read_settings(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(json!({}));
    }
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        crate::bail_code!(Code::Conflict, "settings file is a symlink; refusing to modify");
    }
    let text = std::fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| crate::error::app_err(Code::Conflict, format!("settings file is not valid JSON ({e}); refusing to modify")))?;
    if !v.is_object() {
        crate::bail_code!(Code::Conflict, "settings file root is not a JSON object; refusing to modify");
    }
    Ok(v)
}

fn guard_managed(path: &Path) -> Result<()> {
    let s = path.display().to_string();
    if s.contains("managed-settings") || s.starts_with("/Library/Application Support/ClaudeCode") || s.starts_with("/etc/claude-code") {
        crate::bail_code!(Code::PolicyBlocked, "refusing to modify enterprise-managed settings");
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct HookPlan {
    pub settings_path: String,
    pub scope: String,
    pub dry_run: bool,
    pub added: Vec<String>,
    pub already_present: Vec<String>,
    pub notes: Vec<String>,
    pub before: Value,
    pub after: Value,
    pub backup: Option<String>,
    pub changed: bool,
}

pub fn install(ctx: &Ctx, scope: &str, project: Option<&Project>, explicit: Option<&Path>, dry_run: bool) -> Result<HookPlan> {
    let path = settings_path(ctx, scope, project, explicit)?;
    guard_managed(&path)?;
    let before = read_settings(&path)?;
    let bin = binary_path()?;
    let version = claude_version(ctx);
    let (entries, mut notes) = planned_entries(ctx, &bin, version.as_deref());
    if before.get("disableAllHooks").and_then(|v| v.as_bool()) == Some(true) {
        notes.push("settings has disableAllHooks=true; hooks will not run until the user changes it".into());
    }
    let mut after = before.clone();
    let obj = after.as_object_mut().expect("object");
    let hooks = obj.entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        crate::bail_code!(Code::Conflict, "settings.hooks is not an object; refusing to modify");
    }
    let hooks = hooks.as_object_mut().unwrap();
    let mut added = Vec::new();
    let mut present = Vec::new();
    let mut created = Vec::new();
    let mut owned = Vec::new();
    for (ev, group) in &entries {
        if !hooks.contains_key(ev) {
            created.push(ev.clone());
        }
        let arr = hooks.entry(ev.clone()).or_insert_with(|| json!([]));
        let Some(arr) = arr.as_array_mut() else {
            crate::bail_code!(Code::Conflict, "settings.hooks.{ev} is not an array; refusing to modify");
        };
        if arr.iter().any(|g| g == group) {
            present.push(ev.clone());
        } else {
            arr.push(group.clone());
            added.push(ev.clone());
        }
        owned.push((ev.clone(), group.clone()));
    }
    let changed = !added.is_empty();
    let mut plan = HookPlan { settings_path: path.display().to_string(), scope: scope.into(), dry_run, added, already_present: present, notes, before, after: after.clone(), backup: None, changed };
    if dry_run || !changed {
        return Ok(plan);
    }
    ctx.ensure_root()?;
    let mut backup = None;
    if path.exists() {
        util::create_private_dir(&ctx.backups_dir())?;
        let b = ctx.backups_dir().join(format!("settings-{}-{}.json", scope, util::now().format("%Y%m%dT%H%M%S%.3f")));
        util::write_private_atomic(&b, &std::fs::read(&path)?)?;
        backup = Some(b.display().to_string());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = serde_json::to_vec_pretty(&after)?;
    out.push(b'\n');
    util::write_private_atomic(&path, &out)?;
    let mut st = load_state(ctx)?;
    let ps = path.display().to_string();
    if let Some(existing) = st.hooks.iter_mut().find(|h| h.settings_path == ps) {
        for e in owned {
            if !existing.entries.contains(&e) {
                existing.entries.push(e);
            }
        }
        existing.created_event_keys.extend(created);
    } else {
        st.hooks.push(OwnedHooks { settings_path: ps, scope: scope.into(), installed_at: util::now_ts(), backup: backup.clone(), entries: owned, created_event_keys: created });
    }
    save_state(ctx, &st)?;
    plan.backup = backup;
    Ok(plan)
}

#[derive(Debug, Serialize)]
pub struct UninstallPlan {
    pub settings_path: String,
    pub dry_run: bool,
    pub removed: Vec<String>,
    pub missing: Vec<String>,
    pub conflicts: Vec<String>,
    pub changed: bool,
}

pub fn uninstall(ctx: &Ctx, scope: &str, project: Option<&Project>, explicit: Option<&Path>, dry_run: bool) -> Result<UninstallPlan> {
    let path = settings_path(ctx, scope, project, explicit)?;
    guard_managed(&path)?;
    let ps = path.display().to_string();
    let mut st = load_state(ctx)?;
    let Some(idx) = st.hooks.iter().position(|h| h.settings_path == ps) else {
        return Ok(UninstallPlan { settings_path: ps, dry_run, removed: vec![], missing: vec![], conflicts: vec![], changed: false });
    };
    let owned = st.hooks[idx].clone();
    let mut settings = read_settings(&path)?;
    let mut removed = Vec::new();
    let mut missing = Vec::new();
    let mut conflicts = Vec::new();
    let bin_cmd_prefix = util::shell_quote(&binary_path()?.display().to_string());
    if let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        for (ev, group) in &owned.entries {
            let Some(arr) = hooks.get_mut(ev).and_then(|a| a.as_array_mut()) else {
                missing.push(ev.clone());
                continue;
            };
            if let Some(pos) = arr.iter().position(|g| g == group) {
                arr.remove(pos);
                removed.push(ev.clone());
            } else if arr.iter().any(|g| g.to_string().contains(&bin_cmd_prefix) || g.to_string().contains(" hook\"")) {
                conflicts.push(format!("{ev}: entry was edited by the user; left unchanged"));
            } else {
                missing.push(ev.clone());
            }
            if arr.is_empty() && owned.created_event_keys.contains(ev) {
                hooks.remove(ev);
            }
        }
    }
    if let Some(obj) = settings.as_object_mut()
        && obj.get("hooks").and_then(|h| h.as_object()).is_some_and(|h| h.is_empty())
    {
        obj.remove("hooks");
    }
    let changed = !removed.is_empty();
    if !dry_run {
        if changed {
            let mut out = serde_json::to_vec_pretty(&settings)?;
            out.push(b'\n');
            util::write_private_atomic(&path, &out)?;
        }
        if conflicts.is_empty() {
            st.hooks.remove(idx);
        } else {
            st.hooks[idx].entries.retain(|(ev, _)| !removed.contains(ev));
        }
        save_state(ctx, &st)?;
    }
    Ok(UninstallPlan { settings_path: ps, dry_run, removed, missing, conflicts, changed })
}

pub fn status(ctx: &Ctx) -> Result<Value> {
    let st = load_state(ctx)?;
    let mut out = Vec::new();
    for h in &st.hooks {
        let s = read_settings(Path::new(&h.settings_path)).unwrap_or(json!({}));
        let mut ok = Vec::new();
        let mut gone = Vec::new();
        for (ev, g) in &h.entries {
            let present = s.get("hooks").and_then(|x| x.get(ev)).and_then(|a| a.as_array()).is_some_and(|a| a.contains(g));
            if present { ok.push(ev.clone()) } else { gone.push(ev.clone()) }
        }
        out.push(json!({"settings_path": h.settings_path, "scope": h.scope, "installed_at": h.installed_at, "present": ok, "missing_or_modified": gone}));
    }
    Ok(json!({"installations": out, "claude_version": claude_version(ctx)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse() {
        assert_eq!(parse_version("2.1.358 (Claude Code)"), Some((2, 1, 358)));
        assert!(parse_version("2.1.358").unwrap() >= MIN_INTERRUPT_VERSION);
        assert!(parse_version("2.1.100").unwrap() < MIN_INTERRUPT_VERSION);
        assert_eq!(parse_version("garbage"), None);
    }

    #[test]
    fn hook_input_forward_compatible() {
        let j = r#"{"session_id":"abc-1","transcript_path":"/x.jsonl","cwd":"/p","hook_event_name":"SessionStart","source":"startup","model":"m","new_field":{"a":1}}"#;
        let h: HookInput = serde_json::from_str(j).unwrap();
        assert_eq!(h.source.as_deref(), Some("startup"));
        assert!(h._extra.contains_key("new_field"));
    }

    #[test]
    fn session_id_validation() {
        assert!(valid_session_id("0d5c1a2e-aaaa-bbbb-cccc-1234567890ab"));
        assert!(!valid_session_id("../../etc"));
        assert!(!valid_session_id(""));
    }
}
