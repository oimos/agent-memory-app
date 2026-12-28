//! Phase 3 acceptance: mock provider jobs, budgets, generations, consolidation, recovery, purge.
//! No real model is ever called: provider.kind is "none" or "mock" throughout.
mod common;
use common::*;
use serde_json::Value;
use std::path::Path;

fn mock_cfg(e: &Env, behavior: &str) {
    e.config(&format!(
        "[provider]\nkind = \"mock\"\nmock_behavior = \"{behavior}\"\n[encoding]\nenabled = true\nmin_new_events = 2\n[consolidation]\nenabled = true\nmin_pending_summaries = 2\n[budget]\nautomation_enabled = true\n"
    ));
}

fn allowance(e: &Env, input: &str, output: &str) {
    e.ok(&e.a, &["budget", "set", "--scope", "global", "--period", "monthly", "--model", "haiku", "--input-tokens", input, "--output-tokens", output, "--basis", "synthetic test allowance"]);
}

fn mock_calls(e: &Env) -> usize {
    std::fs::read_to_string(e.data.join("mock_provider_calls.jsonl")).map(|s| s.lines().count()).unwrap_or(0)
}

fn append(e: &Env, sid: &str, base: &str, texts: &[&str]) {
    let f = e.session_file(&e.a, sid);
    let mut args = vec!["fixture", "append", "--file", f.to_str().unwrap(), "--session", sid, "--cwd", e.a.to_str().unwrap(), "--base-time", base];
    for t in texts {
        args.push("--text");
        args.push(t);
    }
    let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let a: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
    e.ok(&e.a, &a);
    e.ok(&e.a, &["sync", "--all"]);
}

fn job_states(e: &Env) -> Vec<(String, String, Value)> {
    let s = e.ok(&e.a, &["jobs", "status"]);
    s["jobs"].as_array().unwrap().iter().map(|j| (j["job_id"].as_str().unwrap().to_string(), j["state"].as_str().unwrap().to_string(), j.clone())).collect()
}

fn active(e: &Env) -> String {
    e.ok(&e.a, &["memory", "list"])["active_generation"].as_str().unwrap().to_string()
}

fn staged(e: &Env) -> Option<String> {
    let l = e.ok(&e.a, &["memory", "list"]);
    l["generations"].as_array().unwrap().iter().filter(|g| g["status"] == "staged").map(|g| g["generation_id"].as_str().unwrap().to_string()).next_back()
}

fn sql(e: &Env, q: &str) -> i64 {
    e.sqlite_count("a", q)
}

fn exec(e: &Env, q: &str) {
    let c = rusqlite::Connection::open(e.root().join("stores/a/memory.sqlite3")).unwrap();
    c.execute_batch(q).unwrap();
}

#[test]
fn p3_01_encode_stage_review_activate_working_set() {
    let e = Env::enrolled();
    let c0 = e.ok(&e.a, &["context", "--topic", "authentication"]);
    assert!(c0["mode"].as_str().unwrap().starts_with("fallback_index"), "{c0}");
    mock_cfg(&e, "normal");
    allowance(&e, "200000", "40000");
    let q = e.ok(&e.a, &["jobs", "enqueue", "--type", "encode"]);
    assert!(q["enqueued"].as_u64().unwrap() >= 2, "{q}");
    let r = e.ok(&e.a, &["jobs", "run", "--max-jobs", "5"]);
    assert!(r["jobs"].as_array().unwrap().iter().all(|j| j["state"] == "succeeded"), "{r}");
    // Model output is only staged: active generation and context are unchanged.
    assert_eq!(active(&e), "gen-0");
    let g = staged(&e).expect("staged generation");
    let c1 = e.ok(&e.a, &["context", "--topic", "authentication"]);
    assert!(c1["mode"].as_str().unwrap().starts_with("fallback_index"), "{c1}");
    let d = e.ok(&e.a, &["memory", "diff", &g]);
    let added = d["added"].as_array().unwrap();
    assert!(!added.is_empty(), "{d}");
    assert!(added.iter().all(|i| !i["evidence"].as_array().unwrap().is_empty()), "every item has evidence: {d}");
    assert!(d["validation_problems"].as_array().unwrap().is_empty(), "{d}");
    // Secrets never become items.
    assert!(!d.to_string().contains("sk-test-SYNTHETIC"), "{d}");
    e.ok(&e.a, &["memory", "activate", &g, "--reason", "reviewed synthetic items"]);
    assert_eq!(active(&e), g);
    let small = e.ok(&e.a, &["context", "--topic", "authentication", "--max-tokens", "80"]);
    assert_eq!(small["mode"], "working_set", "{small}");
    assert!(small["estimated_tokens"].as_u64().unwrap() <= 80, "{small}");
    let c2 = e.ok(&e.a, &["context", "--topic", "authentication", "--max-tokens", "1500"]);
    assert!(c2["estimated_tokens"].as_u64().unwrap() <= 1500, "{c2}");
    assert!(c2["text"].as_str().unwrap().contains("session cookie"), "{c2}");
    let its = c2["items"].as_array().unwrap();
    assert!(!its.is_empty() && its.iter().all(|i| i["confidence"].as_str().unwrap().starts_with("model_derived")), "{c2}");
    let items = e.ok(&e.a, &["memory", "items"]);
    let a = &items["items"][0]["admission"];
    for k in ["score", "status_weight", "freshness"] {
        assert!(!a[k].is_null(), "admission component {k} missing: {a}");
    }
    // Change log recorded the activation.
    assert!(sql(&e, "SELECT count(*) FROM change_log WHERE kind LIKE '%activate%'") >= 1);
}

#[test]
fn p3_02_gates_idempotency_invalid_outputs() {
    let e = Env::enrolled();
    // Default provider none: enqueue works, run is blocked, provider never invoked.
    e.config("[encoding]\nenabled = true\nmin_new_events = 2\n[budget]\nautomation_enabled = true\n");
    allowance(&e, "200000", "40000");
    let q = e.ok(&e.a, &["jobs", "enqueue"]);
    let n = q["enqueued"].as_u64().unwrap() as usize;
    assert!(n >= 2);
    let r = e.ok(&e.a, &["jobs", "run", "--max-jobs", "5"]);
    assert_eq!(r["ran"], 0);
    assert!(r["blocked"].as_str().unwrap().contains("none"), "{r}");
    assert_eq!(mock_calls(&e), 0);
    assert!(job_states(&e).iter().all(|j| j.1 == "pending"));

    mock_cfg(&e, "normal");
    e.ok(&e.a, &["jobs", "run", "--max-jobs", "10"]);
    assert_eq!(mock_calls(&e), n, "one provider call per job");
    // Idempotent: nothing new to enqueue, no new calls.
    let q2 = e.ok(&e.a, &["jobs", "enqueue"]);
    assert_eq!(q2["enqueued"], 0, "{q2}");
    e.ok(&e.a, &["jobs", "run"]);
    assert_eq!(mock_calls(&e), n);

    // Internal worker env is refused (recursion guard).
    let o = e.cmd(&e.a, &["--json", "jobs", "run"]).env("CCMEM_INTERNAL_WORKER", "1").output().unwrap();
    assert_eq!(o.status.code(), Some(4));

    // Invalid JSON → failed (not retried); session is then blocked until resolved.
    mock_cfg(&e, "invalid_json");
    append(&e, "sess-p2", "2026-10-05T09:00:00Z", &["認証のセッション期限は 8 時間に決定しました", "了解です。セッション期限 8 時間を採用します。"]);
    let q3 = e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-p2"]);
    let jid = q3["sessions"][0]["job_id"].as_str().unwrap().to_string();
    let r3 = e.ok(&e.a, &["jobs", "run", "--job", &jid]);
    assert_eq!(r3["jobs"][0]["state"], "failed", "{r3}");
    let q4 = e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-p2"]);
    assert_eq!(q4["sessions"][0]["skipped"], "unresolved_job", "{q4}");
    mock_cfg(&e, "normal");
    e.ok(&e.a, &["jobs", "resolve", &jid, "--action", "retry", "--reason", "provider fixed"]);
    let r4 = e.ok(&e.a, &["jobs", "run", "--job", &jid]);
    assert_eq!(r4["jobs"][0]["state"], "succeeded", "{r4}");

    // Invented evidence IDs are rejected.
    mock_cfg(&e, "bad_evidence");
    append(&e, "sess-p3", "2026-10-06T09:00:00Z", &["デプロイは毎週火曜に決定", "承知しました。毎週火曜のデプロイを採用します。"]);
    let q5 = e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-p3"]);
    let j5 = q5["sessions"][0]["job_id"].as_str().unwrap().to_string();
    e.ok(&e.a, &["jobs", "run", "--job", &j5]);
    let st = job_states(&e).into_iter().find(|j| j.0 == j5).unwrap();
    assert_eq!(st.1, "failed");
    assert!(st.2["last_error"].as_str().unwrap().contains("not supplied"), "{}", st.2);

    // No new information → no-op success, cursor advanced (nothing re-enqueued).
    mock_cfg(&e, "no_new_info");
    e.ok(&e.a, &["jobs", "resolve", &j5, "--action", "cancel", "--reason", "test"]);
    append(&e, "sess-p4", "2026-10-07T09:00:00Z", &["今日はありがとう、また明日。こちらは雑談です。", "どういたしまして。また明日よろしくお願いします。"]);
    let q6 = e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-p4"]);
    let j6 = q6["sessions"][0]["job_id"].as_str().unwrap().to_string();
    let r6 = e.ok(&e.a, &["jobs", "run", "--job", &j6]);
    assert_eq!(r6["jobs"][0]["state"], "succeeded");
    assert_eq!(r6["jobs"][0]["no_op"], true, "{r6}");
    let q7 = e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-p4"]);
    assert_eq!(q7["sessions"][0]["skipped"], "below_min_new_events", "{q7}");
}

#[test]
fn p3_03_consolidation_supersession_and_conflict() {
    let e = Env::enrolled();
    mock_cfg(&e, "normal");
    allowance(&e, "500000", "100000");
    append(&e, "sess-c1", "2026-10-10T09:00:00Z", &["キャッシュは CACHE_TTL_SECS=600 を採用 (decided)", "了解、CACHE_TTL_SECS=600 で決定しました。"]);
    append(&e, "sess-c2", "2026-10-12T09:00:00Z", &["訂正: CACHE_TTL_SECS=120 に決定 (correction)", "了解、CACHE_TTL_SECS=120 に変更しました。"]);
    append(&e, "sess-c3", "2026-10-14T09:00:00Z", &["リトライは RETRY_LIMIT=3 に決定", "RETRY_LIMIT=3 を採用します。"]);
    append(&e, "sess-c4", "2026-10-14T09:00:00Z", &["リトライは RETRY_LIMIT=5 に決定", "RETRY_LIMIT=5 を採用します。"]);
    let raw_before = sql(&e, "SELECT count(*) FROM raw_records");
    e.ok(&e.a, &["jobs", "enqueue", "--type", "encode"]);
    e.ok(&e.a, &["jobs", "run", "--max-jobs", "10"]);
    let q = e.ok(&e.a, &["jobs", "enqueue", "--type", "consolidate"]);
    assert_eq!(q["created"], true, "{q}");
    assert!(q["new_items"].as_u64().unwrap() > 0);
    // Delta input: ranges list only new + same-topic context items.
    let js = job_states(&e);
    let cj = js.iter().find(|j| j.2["job_type"] == "consolidate").unwrap();
    let r = e.ok(&e.a, &["jobs", "run", "--job", &cj.0]);
    assert_eq!(r["jobs"][0]["state"], "succeeded", "{r}");
    assert_eq!(sql(&e, "SELECT count(*) FROM raw_records"), raw_before, "consolidation never rewrites L2");
    let g = staged(&e).unwrap();
    let d = e.ok(&e.a, &["memory", "diff", &g]);
    let s = d.to_string();
    assert!(s.contains("superseded"), "{d}");
    assert!(s.contains("disputed"), "{d}");
    e.ok(&e.a, &["memory", "activate", &g, "--reason", "reviewed"]);
    let items = e.ok(&e.a, &["memory", "items", "--topic", "deployment"]);
    let arr = items["items"].as_array().unwrap();
    let cur = arr.iter().find(|i| i["status"] == "current" && i["statement"].as_str().unwrap().contains("CACHE_TTL_SECS=120")).expect("current 120");
    assert!(!cur["evidence"].as_array().unwrap().is_empty());
    let old = arr.iter().find(|i| i["status"] == "superseded" && i["statement"].as_str().unwrap().contains("CACHE_TTL_SECS=600")).expect("superseded 600");
    assert_eq!(old["stale"], true, "{old}");
    let c = e.ok(&e.a, &["context", "--topic", "deployment", "--max-tokens", "800"]);
    let t = c["text"].as_str().unwrap();
    let p120 = t.find("CACHE_TTL_SECS=120").expect("120 in context");
    if let Some(p600) = t.find("CACHE_TTL_SECS=600") {
        assert!(p120 < p600, "current before superseded: {t}");
    }
}

#[test]
fn p3_04_budget_gates_and_isolation() {
    let e = Env::enrolled();
    // Automation off → scheduled maintenance never calls the provider; manual run budget-blocked.
    e.config("[provider]\nkind = \"mock\"\n[encoding]\nenabled = true\nmin_new_events = 2\n");
    e.ok(&e.a, &["jobs", "enqueue"]);
    let r = e.ok(&e.a, &["jobs", "run"]);
    assert_eq!(r["jobs"][0]["state"], "budget_blocked", "{r}");
    assert_eq!(mock_calls(&e), 0);
    // Automation on, no allowance → blocked.
    mock_cfg(&e, "normal");
    let r = e.ok(&e.a, &["jobs", "run"]);
    assert_eq!(r["jobs"][0]["state"], "budget_blocked", "{r}");
    assert!(r["jobs"][0]["reason"].as_str().unwrap().contains("allowance"));
    // Tiny allowance → blocked, zero calls.
    allowance(&e, "50", "10");
    let r = e.ok(&e.a, &["jobs", "run"]);
    assert_eq!(r["jobs"][0]["state"], "budget_blocked", "{r}");
    assert_eq!(mock_calls(&e), 0);
    // Deterministic features still work while blocked.
    assert!(!hits(&e.ok(&e.a, &["search", "session cookie"])).is_empty());
    e.ok(&e.a, &["sync", "--all"]);
    // Provider disabled while pending → stays pending/blocked, no calls.
    e.config("[encoding]\nenabled = true\n[budget]\nautomation_enabled = true\n");
    let r = e.ok(&e.a, &["jobs", "run"]);
    assert_eq!(r["ran"], 0);
    assert_eq!(mock_calls(&e), 0);

    // Model mismatch → failed and the run stops.
    mock_cfg(&e, "model_mismatch");
    allowance(&e, "500000", "100000");
    let r = e.ok(&e.a, &["jobs", "run", "--max-jobs", "5"]);
    assert_eq!(r["ran"], 1, "{r}");
    assert_eq!(r["jobs"][0]["reason"], "model_mismatch", "{r}");
    assert_eq!(r["stopped"], "model mismatch");

    // Missing usage → succeeded but usage uncertain.
    mock_cfg(&e, "missing_usage");
    let r = e.ok(&e.a, &["jobs", "run"]);
    assert_eq!(r["jobs"][0]["usage_state"], "uncertain", "{r}");
    let b = e.ok(&e.a, &["budget", "status"]);
    assert!(b.to_string().contains("uncertain"), "{b}");

    // Concurrency 1: a held global job lock makes a second runner skip.
    mock_cfg(&e, "normal");
    let lock = e.data.join("llm-jobs.lock");
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock).unwrap();
    use std::os::fd::AsRawFd;
    assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let r = e.ok(&e.a, &["jobs", "run"]);
    assert!(r["skipped"].as_str().unwrap_or("").contains("global lock"), "{r}");
    drop(f);
}

#[test]
fn p3_04b_period_rollover_and_max_jobs() {
    let mut e = Env::enrolled();
    mock_cfg(&e, "normal");
    e.now = Some("2026-10-31T14:30:00Z".into()); // 23:30 JST, October
    e.ok(&e.a, &["budget", "set", "--scope", "global", "--period", "monthly", "--model", "haiku", "--input-tokens", "100000", "--output-tokens", "20000", "--max-jobs", "1", "--basis", "synthetic"]);
    e.ok(&e.a, &["jobs", "enqueue"]);
    let r = e.ok(&e.a, &["jobs", "run", "--max-jobs", "5"]);
    assert_eq!(r["jobs"][0]["state"], "succeeded", "{r}");
    assert_eq!(r["jobs"][1]["state"], "budget_blocked", "max_jobs=1 per period: {r}");
    // 2026-10-31T15:30Z is already November in Asia/Tokyo → new period.
    e.now = Some("2026-10-31T15:30:00Z".into());
    let r = e.ok(&e.a, &["jobs", "run"]);
    assert_eq!(r["jobs"][0]["state"], "succeeded", "{r}");
}

#[test]
fn p3_05_crash_recovery_and_retry_bounds() {
    let mut e = Env::enrolled();
    mock_cfg(&e, "normal");
    allowance(&e, "500000", "100000");
    e.ok(&e.a, &["jobs", "enqueue"]);
    // Crash after reservation: job left running; later recovered as uncertain (not re-run).
    let o = e.cmd(&e.a, &["--json", "jobs", "run"]).env("CCMEM_FAILPOINT", "job_after_reserve").output().unwrap();
    assert!(!o.status.success());
    let running: Vec<_> = job_states(&e).into_iter().filter(|j| j.1 == "running").collect();
    assert_eq!(running.len(), 1);
    let jid = running[0].0.clone();
    e.now = Some("2027-01-15T00:00:00Z".into());
    let calls = mock_calls(&e);
    let r = e.ok(&e.a, &["jobs", "run", "--job", &jid]);
    assert!(r["recovered"].to_string().contains("uncertain"), "{r}");
    assert_eq!(mock_calls(&e), calls, "uncertain jobs are never auto-retried");
    assert_eq!(job_states(&e).into_iter().find(|j| j.0 == jid).unwrap().1, "uncertain");
    e.ok(&e.a, &["jobs", "resolve", &jid, "--action", "retry", "--reason", "checked"]);
    let r = e.ok(&e.a, &["jobs", "run", "--job", &jid]);
    assert_eq!(r["jobs"][0]["state"], "succeeded", "{r}");

    // Crash after lease (before reservation): lease expires → pending → succeeds.
    e.now = None;
    let o = e.cmd(&e.a, &["--json", "jobs", "run"]).env("CCMEM_FAILPOINT", "job_after_lease").output().unwrap();
    assert!(!o.status.success());
    let leased: Vec<_> = job_states(&e).into_iter().filter(|j| j.1 == "leased").collect();
    assert_eq!(leased.len(), 1);
    e.now = Some("2027-01-15T00:00:00Z".into());
    let r = e.ok(&e.a, &["jobs", "run", "--job", &leased[0].0]);
    assert_eq!(r["jobs"][0]["state"], "succeeded", "{r}");

    // Retryable errors back off and are bounded by max_attempts.
    mock_cfg(&e, "error_retryable");
    let pending: Vec<_> = job_states(&e).into_iter().filter(|j| j.1 == "pending").collect();
    let jid = pending[0].0.clone();
    let r = e.ok(&e.a, &["jobs", "run", "--job", &jid]);
    assert_eq!(r["jobs"][0]["state"], "retryable", "{r}");
    assert!(r["jobs"][0]["next_eligible_at"].as_str().unwrap() > "2027-01-15T00:00:00", "{r}");
    // Not eligible yet without --job; then retry far in the future until bounded.
    let mut last = String::new();
    for day in 16..20 {
        e.now = Some(format!("2027-01-{day}T00:00:00Z"));
        let r = e.ok(&e.a, &["jobs", "run", "--job", &jid]);
        last = r["jobs"][0]["state"].as_str().unwrap_or("").to_string();
        if last == "failed" {
            break;
        }
    }
    assert_eq!(last, "failed");
    let j = job_states(&e).into_iter().find(|j| j.0 == jid).unwrap();
    assert_eq!(j.2["attempts"], 3, "{}", j.2);
}

#[test]
fn p3_06_rebuild_versioning_rollback_purge() {
    let e = Env::enrolled();
    let before: Vec<String> = hits(&e.ok(&e.a, &["search", "session cookie"])).iter().map(|h| h["event_id"].to_string()).collect();
    let rb = e.ok(&e.a, &["rebuild"]);
    assert_eq!(rb["index_generation"], "idx-2", "{rb}");
    let after: Vec<String> = hits(&e.ok(&e.a, &["search", "session cookie"])).iter().map(|h| h["event_id"].to_string()).collect();
    assert_eq!(before, after);
    // Failed rebuild leaves the previous index in place.
    let o = e.cmd(&e.a, &["--json", "rebuild"]).env("CCMEM_FAILPOINT_ERR", "rebuild_before_switch").output().unwrap();
    assert!(!o.status.success());
    let after2: Vec<String> = hits(&e.ok(&e.a, &["search", "session cookie"])).iter().map(|h| h["event_id"].to_string()).collect();
    assert_eq!(before, after2);
    assert_eq!(e.ok(&e.a, &["status"])["index_generation"], "idx-2");

    // Two generations, activate both, then rollback.
    mock_cfg(&e, "normal");
    allowance(&e, "500000", "100000");
    e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-a1"]);
    e.ok(&e.a, &["jobs", "run"]);
    let g1 = staged(&e).unwrap();
    e.ok(&e.a, &["memory", "activate", &g1, "--reason", "r1"]);
    e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-a2"]);
    e.ok(&e.a, &["jobs", "run"]);
    let g2 = staged(&e).unwrap();
    assert_ne!(g1, g2);
    e.ok(&e.a, &["memory", "activate", &g2, "--reason", "r2"]);
    let (code, _) = e.err(&e.a, &["memory", "rollback"]);
    assert_eq!(code, 2, "rollback requires --reason");
    e.ok(&e.a, &["memory", "rollback", "--reason", "regression check"]);
    assert_eq!(active(&e), g1);
    assert!(sql(&e, "SELECT count(*) FROM change_log WHERE kind LIKE '%rollback%'") >= 1);

    // Purge: confirmation, dry run, then real purge across generations.
    let (code, _) = e.err(&e.a, &["purge", "--session", "sess-a1"]);
    assert_eq!(code, 10);
    let ev_before = sql(&e, "SELECT count(*) FROM events");
    let dry = e.ok(&e.a, &["purge", "--session", "sess-a1", "--dry-run"]);
    assert!(dry["would_delete"]["events"].as_i64().unwrap() > 0, "{dry}");
    assert_eq!(sql(&e, "SELECT count(*) FROM events"), ev_before);
    e.ok(&e.a, &["purge", "--session", "sess-a1", "--yes"]);
    assert_eq!(sql(&e, "SELECT count(*) FROM events WHERE session_id='sess-a1'"), 0);
    assert_eq!(
        sql(
            &e,
            "SELECT count(*) FROM memory_items m JOIN evidence_links l ON l.derived_id=m.item_id AND l.generation_id=m.generation_id WHERE m.state='active' AND l.event_id NOT IN (SELECT event_id FROM events)"
        ),
        0
    );
    assert!(hits(&e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"])).is_empty());
    // Purged data cannot come back via rollback to the older generation or via re-sync.
    let _ = e.run(&e.a, &["--json", "memory", "rollback", "--to", &g2, "--reason", "x"]);
    let c = e.ok(&e.a, &["context", "--topic", "authentication"]);
    assert!(!c["text"].as_str().unwrap().contains("AUTH_TIMEOUT_MS"), "{c}");
    e.ok(&e.a, &["sync", "--all"]);
    assert_eq!(sql(&e, "SELECT count(*) FROM events WHERE session_id='sess-a1'"), 0, "purged sessions are not re-imported");

    // Integrity: a fake evidence link blocks activation.
    e.ok(&e.a, &["jobs", "enqueue", "--session", "sess-a3"]);
    e.ok(&e.a, &["jobs", "run"]);
    let g3 = staged(&e).expect("staged generation for integrity check");
    exec(
        &e,
        &format!(
            "INSERT INTO evidence_links(generation_id, derived_kind, derived_id, event_id, relation) SELECT generation_id, 'item', item_id, 'evt-fake-0000', 'extracted_from' FROM memory_items WHERE generation_id='{g3}' AND state='active' LIMIT 1"
        ),
    );
    let (code, _) = e.err(&e.a, &["memory", "activate", &g3, "--reason", "x"]);
    assert_eq!(code, 7);
    // Uninstall dry-run changes nothing.
    let cfg = std::fs::read_to_string(e.data.join("config.toml")).unwrap();
    e.ok(&e.a, &["uninstall", "--dry-run"]);
    assert_eq!(std::fs::read_to_string(e.data.join("config.toml")).unwrap(), cfg);
    assert!(Path::new(&e.root().join("stores/a/memory.sqlite3")).exists());
}
