//! User LaunchAgent for three-hourly reconciliation (StartCalendarInterval + RunAtLoad,
//! no KeepAlive). Install/uninstall only on explicit command; launchctl path configurable
//! so tests can use a fake.

use crate::app::Ctx;
use crate::error::Code;
use crate::hooks::{self, OwnedPlist};
use crate::util;
use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::PathBuf;

fn xml_escape(s: &str) -> String {
    util::html_escape(s)
}

pub fn plist_path(ctx: &Ctx) -> Result<PathBuf> {
    Ok(util::home_dir()?.join("Library/LaunchAgents").join(format!("{}.plist", ctx.config.scheduler.label)))
}

pub fn program_arguments(ctx: &Ctx) -> Result<Vec<String>> {
    let mut v = vec![hooks::binary_path()?.display().to_string()];
    if ctx.root_explicit {
        v.push("--home".into());
        v.push(ctx.root.display().to_string());
    }
    v.push("--quiet".into());
    v.push("maintenance".into());
    Ok(v)
}

pub fn render_plist(ctx: &Ctx) -> Result<String> {
    let label = &ctx.config.scheduler.label;
    if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_') {
        crate::bail_code!(Code::Usage, "scheduler.label contains unsupported characters");
    }
    let args = program_arguments(ctx)?;
    let logs = ctx.logs_dir();
    let mut s = String::new();
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    s.push_str("<plist version=\"1.0\">\n<dict>\n");
    s.push_str(&format!("  <key>Label</key>\n  <string>{}</string>\n", xml_escape(label)));
    s.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for a in &args {
        s.push_str(&format!("    <string>{}</string>\n", xml_escape(a)));
    }
    s.push_str("  </array>\n");
    s.push_str("  <key>StartCalendarInterval</key>\n  <array>\n");
    let mut hours = ctx.config.scheduler.hours.clone();
    hours.sort_unstable();
    hours.dedup();
    for h in hours {
        s.push_str(&format!("    <dict>\n      <key>Hour</key>\n      <integer>{h}</integer>\n      <key>Minute</key>\n      <integer>0</integer>\n    </dict>\n"));
    }
    s.push_str("  </array>\n");
    s.push_str(&format!("  <key>RunAtLoad</key>\n  <{}/>\n", if ctx.config.scheduler.run_at_load { "true" } else { "false" }));
    s.push_str("  <key>ProcessType</key>\n  <string>Background</string>\n");
    s.push_str("  <key>LowPriorityIO</key>\n  <true/>\n");
    s.push_str("  <key>Nice</key>\n  <integer>10</integer>\n");
    s.push_str(&format!("  <key>StandardOutPath</key>\n  <string>{}</string>\n", xml_escape(&logs.join("maintenance.out.log").display().to_string())));
    s.push_str(&format!("  <key>StandardErrorPath</key>\n  <string>{}</string>\n", xml_escape(&logs.join("maintenance.err.log").display().to_string())));
    s.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n    <key>PATH</key>\n    <string>/usr/bin:/bin:/usr/sbin:/sbin</string>\n  </dict>\n");
    s.push_str("</dict>\n</plist>\n");
    Ok(s)
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

fn launchctl(ctx: &Ctx, args: &[&str]) -> Result<(bool, String)> {
    let out = std::process::Command::new(&ctx.config.scheduler.launchctl_path).args(args).env(hooks::INTERNAL_ENV, "1").stdin(std::process::Stdio::null()).output()?;
    let msg = String::from_utf8_lossy(&out.stderr).chars().take(400).collect::<String>();
    Ok((out.status.success(), util::sanitize_text(&msg)))
}

#[derive(Debug, Serialize)]
pub struct SchedPlan {
    pub plist_path: String,
    pub label: String,
    pub dry_run: bool,
    pub plist: String,
    pub changed: bool,
    pub loaded: Option<bool>,
    pub launchctl_message: Option<String>,
    pub manual_steps: Vec<String>,
}

pub fn install(ctx: &Ctx, dry_run: bool, load: bool) -> Result<SchedPlan> {
    if ctx.config.scheduler.provider != "launchd" {
        crate::bail_code!(Code::Usage, "scheduler.provider must be 'launchd' on macOS");
    }
    let path = plist_path(ctx)?;
    let plist = render_plist(ctx)?;
    let label = ctx.config.scheduler.label.clone();
    let domain = format!("gui/{}", uid());
    let manual = vec![
        format!("launchctl bootstrap {domain} {}", util::shell_quote(&path.display().to_string())),
        format!("launchctl print {domain}/{label}"),
        format!("launchctl kickstart {domain}/{label}   # optional manual run"),
    ];
    let existing = std::fs::read_to_string(&path).ok();
    let mut st = hooks::load_state(ctx)?;
    if let Some(e) = &existing
        && *e != plist
        && st.scheduler.as_ref().is_none_or(|o| o.sha != util::hash_hex(e.as_bytes()))
    {
        crate::bail_code!(Code::Conflict, "a different plist exists at {} and is not owned by ccmem", path.display());
    }
    let changed = existing.as_deref() != Some(plist.as_str());
    let mut plan = SchedPlan { plist_path: path.display().to_string(), label: label.clone(), dry_run, plist: plist.clone(), changed, loaded: None, launchctl_message: None, manual_steps: manual };
    if dry_run {
        return Ok(plan);
    }
    ctx.ensure_root()?;
    util::create_private_dir(&ctx.logs_dir())?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    if changed {
        util::write_private_atomic(&path, plist.as_bytes())?;
        // launchd requires the plist to be readable by the user; 0600 suffices for a user agent.
    }
    let was_loaded = st.scheduler.as_ref().is_some_and(|o| o.loaded);
    let mut loaded = was_loaded && !changed;
    if load {
        if was_loaded {
            let _ = launchctl(ctx, &["bootout", &format!("{domain}/{label}")]);
        }
        let (ok, msg) = launchctl(ctx, &["bootstrap", &domain, &path.display().to_string()])?;
        plan.loaded = Some(ok);
        plan.launchctl_message = if msg.is_empty() { None } else { Some(msg) };
        loaded = ok;
    }
    st.scheduler = Some(OwnedPlist { path: path.display().to_string(), label: label.clone(), sha: util::hash_hex(plist.as_bytes()), installed_at: util::now_ts(), loaded });
    hooks::save_state(ctx, &st)?;
    Ok(plan)
}

pub fn uninstall(ctx: &Ctx, dry_run: bool) -> Result<Value> {
    let path = plist_path(ctx)?;
    let mut st = hooks::load_state(ctx)?;
    let label = ctx.config.scheduler.label.clone();
    let domain = format!("gui/{}", uid());
    let existing = std::fs::read_to_string(&path).ok();
    let owned = st.scheduler.clone();
    let matches = match (&existing, &owned) {
        (Some(e), Some(o)) => util::hash_hex(e.as_bytes()) == o.sha,
        _ => false,
    };
    if existing.is_some() && !matches {
        crate::bail_code!(Code::Conflict, "plist at {} differs from the ccmem-owned version (or is not owned); left unchanged", path.display());
    }
    if dry_run || existing.is_none() {
        return Ok(json!({"plist_path": path, "dry_run": dry_run, "would_remove": existing.is_some(), "removed": false}));
    }
    let (ok, msg) =
        if owned.as_ref().is_some_and(|o| o.loaded) { launchctl(ctx, &["bootout", &format!("{domain}/{label}")])? } else { (true, "not loaded by ccmem; launchctl not called".to_string()) };
    std::fs::remove_file(&path)?;
    st.scheduler = None;
    hooks::save_state(ctx, &st)?;
    Ok(json!({"plist_path": path, "dry_run": false, "removed": true, "bootout_ok": ok, "launchctl_message": msg}))
}

pub fn status(ctx: &Ctx) -> Result<Value> {
    let path = plist_path(ctx)?;
    let st = hooks::load_state(ctx)?;
    let existing = std::fs::read_to_string(&path).ok();
    let owned_match = match (&existing, &st.scheduler) {
        (Some(e), Some(o)) => Some(util::hash_hex(e.as_bytes()) == o.sha),
        _ => None,
    };
    let loaded = if existing.is_some() { launchctl(ctx, &["print", &format!("gui/{}/{}", uid(), ctx.config.scheduler.label)]).map(|(ok, _)| ok).ok() } else { None };
    Ok(json!({
        "plist_path": path,
        "installed": existing.is_some(),
        "owned_and_unmodified": owned_match,
        "loaded": loaded,
        "hours": ctx.config.scheduler.hours,
        "run_at_load": ctx.config.scheduler.run_at_load,
        "keep_alive": false
    }))
}
