//! `ccmem report --out PATH`: standalone static HTML built from the same aggregates as the
//! dashboard API (no second logic implementation). Offline: inline CSS, no scripts, no external
//! assets. Every dynamic string is HTML-escaped. Read-only against the project DB.
use crate::aggregates;
use crate::analytics::{self, Window};
use crate::app::Ctx;
use crate::error::Code;
use crate::registry::Project;
use crate::util::{self, html_escape as esc};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;

const CSS: &str = "body{font:14px/1.45 -apple-system,system-ui,sans-serif;margin:24px;color:#1d2330;background:#fff}h1{font-size:20px}h2{font-size:16px;margin-top:28px;border-bottom:1px solid #dde2ea;padding-bottom:4px}table{border-collapse:collapse;margin:8px 0;min-width:320px}td,th{border:1px solid #dde2ea;padding:4px 8px;text-align:left;vertical-align:top}th{background:#f4f6f9}.muted{color:#5b6475}.bar{display:inline-block;height:10px;background:#3b6fd6;vertical-align:middle}code{background:#f4f6f9;padding:0 3px}@media (prefers-color-scheme:dark){body{background:#14171d;color:#e4e8ef}th{background:#20252e}td,th{border-color:#323946}code{background:#20252e}.muted{color:#9aa3b2}}";

fn cell(v: &Value) -> String {
    match v {
        Value::Null => "<span class=\"muted\">null (unavailable)</span>".into(),
        Value::String(s) => esc(s),
        Value::Number(n) => n.as_f64().map(|f| if f.fract() == 0.0 { format!("{}", f as i64) } else { format!("{f:.3}") }).unwrap_or_default(),
        Value::Bool(b) => b.to_string(),
        other => esc(&other.to_string()),
    }
}

fn kv_table(rows: &[(&str, &Value)]) -> String {
    let mut s = String::from("<table><tr><th>metric</th><th>value</th></tr>");
    for (k, v) in rows {
        s.push_str(&format!("<tr><td>{}</td><td>{}</td></tr>", esc(k), cell(v)));
    }
    s.push_str("</table>");
    s
}

fn map_table(title: &str, m: &Value) -> String {
    let mut s = format!("<table><tr><th>{}</th><th>count</th></tr>", esc(title));
    match m.as_object() {
        Some(o) if !o.is_empty() => {
            for (k, v) in o {
                s.push_str(&format!("<tr><td>{}</td><td>{}</td></tr>", esc(k), cell(v)));
            }
        }
        _ => s.push_str("<tr><td colspan=\"2\" class=\"muted\">no data</td></tr>"),
    }
    s.push_str("</table>");
    s
}

pub fn render(ctx: &Ctx, p: &Project, w: &Window) -> Result<String> {
    let db = aggregates::snapshot(p)?;
    let c = &db.conn;
    let ov = aggregates::overview(c, p, w)?;
    let rt = aggregates::retrieval(c, p, w, 0, 20)?;
    let us = analytics::usage_conn(ctx, c, p, w)?;
    let he = aggregates::health(ctx, c, p, w)?;
    let mut h = String::new();
    h.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    h.push_str("<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:\">");
    h.push_str("<meta name=\"referrer\" content=\"no-referrer\"><title>CCMEM report</title>");
    h.push_str(&format!("<style>{CSS}</style></head><body>"));
    h.push_str(&format!(
        "<h1>CCMEM report — {}</h1><p class=\"muted\">Period (UTC): {} → {} (end exclusive) · generated {} · config {} · v{} · estimates use {} (not billing). Static, offline, read-only summary; the machine-readable artifact is <code>ccmem export --profile improvement</code>.</p>",
        esc(&p.alias), esc(&w.from), esc(&w.to), esc(&util::now_ts()), esc(&ctx.config.hash()), env!("CARGO_PKG_VERSION"), util::ESTIMATION_METHOD
    ));
    h.push_str("<h2>Overview</h2>");
    h.push_str(&kv_table(&[
        ("known sources", &ov["coverage"]["known_sources"]),
        ("missing sources", &ov["coverage"]["missing_sources"]),
        ("pending index", &ov["coverage"]["pending_index"]),
        ("sessions", &ov["totals"]["sessions"]),
        ("events (all)", &ov["totals"]["events"]),
        ("events in period", &ov["totals"]["events_in_window"]),
        ("retrieval ops in period", &ov["totals"]["retrieval_ops_in_window"]),
        ("last sync", &ov["last_sync"]["ended_at"]),
        ("last sync freshness", &ov["last_sync"]["freshness"]),
    ]));
    h.push_str(&map_table("unresolved gap kind", &ov["coverage"]["unresolved_gaps"]));
    h.push_str("<h2>Retrieval activity by day</h2><table><tr><th>date</th><th>search</th><th>read</th><th>context</th><th>zero-result search</th><th></th></tr>");
    let trend = ov["retrieval_trend"].as_array().cloned().unwrap_or_default();
    let maxv = trend.iter().map(|d| d["search"].as_i64().unwrap_or(0) + d["read"].as_i64().unwrap_or(0) + d["context"].as_i64().unwrap_or(0)).max().unwrap_or(0).max(1);
    if trend.is_empty() {
        h.push_str("<tr><td colspan=\"6\" class=\"muted\">no retrieval operations in period</td></tr>");
    }
    for d in &trend {
        let tot = d["search"].as_i64().unwrap_or(0) + d["read"].as_i64().unwrap_or(0) + d["context"].as_i64().unwrap_or(0);
        h.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><span class=\"bar\" style=\"width:{}px\"></span></td></tr>",
            cell(&d["date"]),
            cell(&d["search"]),
            cell(&d["read"]),
            cell(&d["context"]),
            cell(&d["zero_result_search"]),
            (tot * 160 / maxv).max(1)
        ));
    }
    h.push_str("</table>");
    h.push_str("<h2>Retrieval</h2>");
    h.push_str(&kv_table(&[
        ("searches (ok)", &rt["zero_result"]["searches"]),
        ("zero-result searches", &rt["zero_result"]["zero_result"]),
        ("zero-result rate (not accuracy)", &rt["zero_result"]["rate"]),
        ("latency p50 ms", &rt["latency_ms"]["p50"]),
        ("latency p95 ms", &rt["latency_ms"]["p95"]),
        ("latency p99 ms", &rt["latency_ms"]["p99"]),
        ("latency samples", &rt["latency_ms"]["n"]),
        ("returned est. tokens p95", &rt["returned_tokens_estimated"]["p95"]),
        ("returned bytes p95", &rt["returned_bytes"]["p95"]),
        ("explicitly correlated traces", &rt["hops_correlated_traces"]["traces"]),
    ]));
    h.push_str(&map_table("command", &rt["counts_by_command"]));
    h.push_str(&map_table("actor", &rt["counts_by_actor"]));
    h.push_str(&map_table("strategy", &rt["strategies"]));
    h.push_str("<h2>Usage</h2><p class=\"muted\">Observed transcript usage fields are distinct categories (input excludes cache read/write) and are not summed. Null = not reported. Company quota is not observed.</p>");
    h.push_str("<table><tr><th>model</th><th>observations</th><th>input</th><th>output</th><th>cache read</th><th>cache write</th></tr>");
    let pm = us["interactive_observed"]["per_model"].as_array().cloned().unwrap_or_default();
    if pm.is_empty() {
        h.push_str("<tr><td colspan=\"6\" class=\"muted\">no observed usage in period</td></tr>");
    }
    for m in &pm {
        let f = |k: &str| format!("{} <span class=\"muted\">(missing {})</span>", cell(&m[k]["observed_sum"]), cell(&m[k]["missing_observations"]));
        h.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            cell(&m["model"]),
            cell(&m["observations"]),
            f("input_tokens"),
            f("output_tokens"),
            f("cache_read_tokens"),
            f("cache_write_tokens")
        ));
    }
    h.push_str("</table>");
    h.push_str(&kv_table(&[
        ("assistant events", &us["interactive_observed"]["coverage"]["assistant_events"]),
        ("assistant events with own usage row", &us["interactive_observed"]["coverage"]["assistant_events_with_usage"]),
        ("retrieval output est. tokens (not model input)", &us["estimated"]["retrieval_output"]["estimated_tokens"]),
        ("bootstrap injections", &us["estimated"]["session_start_injections"]["count"]),
        ("background ledger", &us["background_jobs"]["ledger"]),
        ("automation enabled", &us["background_jobs"]["automation_enabled"]),
    ]));
    h.push_str("<h2>System health</h2>");
    h.push_str(&kv_table(&[
        ("integrity quick_check", &he["integrity"]["quick_check"]),
        ("sync wall ms p50", &he["sync_wall_ms"]["p50"]),
        ("sync wall ms p95", &he["sync_wall_ms"]["p95"]),
        ("sync samples", &he["sync_wall_ms"]["n"]),
        ("sync peak RSS bytes p95", &he["sync_peak_rss_bytes"]["p95"]),
        ("scheduler runs", &he["scheduler_runs"]),
        ("db bytes", &he["storage"]["db_bytes"]),
        ("wal bytes", &he["storage"]["wal_bytes"]),
        ("hooks installed (ccmem state)", &he["integrations"]["hooks_installed"]),
        ("scheduler installed (ccmem state)", &he["integrations"]["scheduler_installed"]),
    ]));
    h.push_str(&map_table("source state", &he["sources_by_state"]));
    h.push_str(&map_table("job state", &he["job_backlog"]));
    let ev = aggregates::evaluations(c, 0, 20)?;
    h.push_str("<h2>Evaluation runs and candidates</h2><p class=\"muted\">Replay = offline retrieval (no model). Evaluate = task evaluation. Compare verdicts are review aids only.</p>");
    h.push_str("<table><tr><th>run</th><th>kind</th><th>created</th><th>strategy / mode</th><th>k</th><th>hit@k</th><th>recall@k</th><th>pass rate</th><th>status</th></tr>");
    let runs = ev["runs"].as_array().cloned().unwrap_or_default();
    if runs.is_empty() {
        h.push_str("<tr><td colspan=\"9\" class=\"muted\">no evaluation runs</td></tr>");
    }
    for r in &runs {
        let metric = |k: &str| match &r["metrics"]["overall"][k]["value"] {
            Value::Null => "—".to_string(),
            v => cell(v),
        };
        let sm = if r["mode"].is_string() { &r["mode"] } else { &r["strategy"] };
        h.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            cell(&r["run_id"]),
            cell(&r["kind"]),
            cell(&r["created_at"]),
            cell(sm),
            cell(&r["k"]),
            metric("hit_at_k"),
            metric("recall_at_k"),
            metric("pass_rate"),
            cell(&r["status"])
        ));
    }
    h.push_str("</table><table><tr><th>candidate</th><th>kind</th><th>status</th><th>hypothesis</th></tr>");
    let cands = ev["candidates"].as_array().cloned().unwrap_or_default();
    if cands.is_empty() {
        h.push_str("<tr><td colspan=\"4\" class=\"muted\">no candidates</td></tr>");
    }
    for k in &cands {
        h.push_str(&format!("<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td></tr>", cell(&k["candidate_id"]), cell(&k["kind"]), cell(&k["status"]), cell(&k["hypothesis"])));
    }
    h.push_str("</table>");
    h.push_str("<h2>Definitions</h2><ul><li>Zero-result rate = ok searches with 0 results / ok searches; it is not an accuracy metric.</li><li>Estimated tokens use a conservative character heuristic; they are not provider-counted tokens or billing.</li><li>Resource figures are per-invocation getrusage of ccmem only, not Claude Code.</li><li>null means unavailable, never zero.</li></ul>");
    h.push_str("</body></html>\n");
    Ok(h)
}

pub fn write(ctx: &Ctx, p: &Project, w: &Window, out: &Path, force: bool) -> Result<Value> {
    let html = render(ctx, p, w)?;
    let abs = util::absolutize(out)?;
    let parent = abs.parent().context("no parent")?;
    if !parent.is_dir() {
        crate::bail_code!(Code::Usage, "output directory does not exist");
    }
    if let Ok(m) = std::fs::symlink_metadata(&abs) {
        if m.file_type().is_symlink() || !m.is_file() {
            crate::bail_code!(Code::PolicyBlocked, "refusing to write through a symlink or non-file");
        }
        if !force {
            crate::bail_code!(Code::Conflict, "output exists; pass --force to replace");
        }
    }
    let mut tmp = tempfile::Builder::new().prefix(".ccmem-report-").permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600)).tempfile_in(parent)?;
    tmp.write_all(html.as_bytes())?;
    tmp.as_file().sync_all()?;
    if force {
        tmp.persist(&abs).map_err(|e| e.error)?;
    } else {
        tmp.persist_noclobber(&abs).map_err(|e| crate::error::app_err(Code::Conflict, format!("not overwriting: {}", e.error)))?;
    }
    Ok(json!({"out": abs.display().to_string(), "bytes": html.len(), "period": w.json(), "external_assets": 0, "scripts": 0}))
}
