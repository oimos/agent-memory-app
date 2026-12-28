//! Phase 1 acceptance tests (P1-01..P1-11) with synthetic fixtures and temp HOME.
mod common;
use common::*;
use serde_json::Value;

const SENT_B: &str = "SENTINEL_B_7731_PROJECT_B_ONLY";

// P1-01: init requires explicit storage; idempotent; unregistered project no collection.
#[test]
fn p1_01_init_and_default_deny() {
    let e = Env::bare();
    let (code, err) = e.err(&e.a, &["init"]);
    assert_eq!(code, 2, "{err}");
    let store = e.root().join("stores/a");
    let r1 = e.ok(&e.a, &["init", "--store", store.to_str().unwrap()]);
    assert_eq!(r1["created"], true);
    let r2 = e.ok(&e.a, &["init", "--store", store.to_str().unwrap()]);
    assert_eq!(r2["created"], false, "idempotent re-init");
    // store inside project without opt-in is refused
    let inside = e.b.join(".ccmem");
    let (code, _) = e.err(&e.b, &["init", "--store", inside.to_str().unwrap()]);
    assert_eq!(code, 4);
    // unenrolled project: commands fail with NotEnrolled and nothing is collected for it
    let (code, _) = e.err(&e.b, &["search", "JWT"]);
    assert_eq!(code, 3);
    let (code, _) = e.err(&e.b, &["status"]);
    assert_eq!(code, 3);
    // refusing home directory itself
    let (code, _) = e.err(&e.home, &["init", "--store", e.root().join("stores/h").to_str().unwrap()]);
    assert_eq!(code, 4);
}

// P1-02: enrollment floor; import preview + apply.
#[test]
fn p1_02_floor_and_import() {
    let mut e = Env::bare();
    e.now = Some("2026-12-01T00:00:00Z".into()); // after all fixture timestamps
    let store = e.root().join("stores/a");
    e.ok(&e.a, &["init", "--store", store.to_str().unwrap()]);
    let s = e.ok(&e.a, &["sync"]);
    assert_eq!(s[0]["records_captured"], 0, "pre-enrollment records must not be captured: {s}");
    assert!(s[0]["pre_enrollment_skipped"].as_u64().unwrap() > 0);
    let r = e.ok(&e.a, &["search", "認証方式", "--no-sync"]);
    assert_eq!(hits(&r).len(), 0);
    let p = e.ok(&e.a, &["import", "--since", "2026-10-02"]);
    assert_eq!(p["applied"], false);
    let n_preview = p["candidate_records"].as_u64().unwrap();
    assert!(n_preview > 0);
    assert_eq!(e.ok(&e.a, &["search", "PostgreSQL", "--no-sync"])["hits"].as_array().unwrap().len(), 0, "preview must not mutate");
    let p = e.ok(&e.a, &["import", "--since", "2026-10-02", "--yes"]);
    assert_eq!(p["applied"], true);
    assert_eq!(p["captured_records"].as_u64().unwrap(), n_preview);
    assert!(!hits(&e.ok(&e.a, &["search", "PostgreSQL", "--no-sync"])).is_empty());
    // records before --since remain uncaptured
    assert!(hits(&e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS", "--no-sync"])).is_empty());
    // import --all captures the rest; re-run is idempotent
    let p = e.ok(&e.a, &["import", "--all", "--yes"]);
    assert!(p["captured_records"].as_u64().unwrap() > 0);
    let p = e.ok(&e.a, &["import", "--all", "--yes"]);
    assert_eq!(p["captured_records"], 0);
    assert!(!hits(&e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS", "--no-sync"])).is_empty());
    // regression: import's tail sync runs under the import's own lock (no self-deadlock/timeout)
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM sync_runs WHERE trigger='import' AND freshness!='current_for_known_sources'"), 0);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM sync_runs WHERE trigger='import' AND lock_wait_ms > 1000"), 0);
    let v = e.ok(&e.a, &["verify"]);
    assert_eq!(v["ok"], true, "{v}");
}

// P1-03: cross-project isolation.
#[test]
fn p1_03_isolation() {
    let e = Env::enrolled();
    let ra = e.ok(&e.a, &["search", SENT_B]);
    assert!(hits(&ra).is_empty(), "project A must not see B's sentinel");
    let rb = e.ok(&e.b, &["search", SENT_B]);
    let hb = hits(&rb);
    assert!(!hb.is_empty());
    let eid = hb[0]["event_id"].as_str().unwrap().to_string();
    // reading B's event from A returns NotFound, never B's content
    let (code, err) = e.err(&e.a, &["read", "--event", &eid]);
    assert_eq!(code, 9);
    assert!(!err.to_string().contains(SENT_B));
    // explicit --project for B works from A's cwd only because B is enrolled; output scoped to B
    let rb2 = e.ok(&e.a, &["--project", e.b.to_str().unwrap(), "search", SENT_B]);
    assert!(!hits(&rb2).is_empty());
    // no B content anywhere in A's store
    let c = rusqlite::Connection::open(e.root().join("stores/a/memory.sqlite3")).unwrap();
    let n: i64 = c.query_row("SELECT count(*) FROM events WHERE text LIKE ?1", [format!("%{SENT_B}%")], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
    let n: i64 = c.query_row("SELECT count(*) FROM raw_records WHERE instr(raw_bytes, ?1) > 0", [SENT_B.as_bytes()], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
    // context for A has no B data
    let ctx = e.ok(&e.a, &["context"]);
    assert!(!ctx.to_string().contains(SENT_B));
}

// P1-04: retrieval quality basics: Japanese, identifiers, short queries, metacharacters.
#[test]
fn p1_04_search_inputs() {
    let e = Env::enrolled();
    let jp = e.ok(&e.a, &["search", "認証方式"]);
    assert!(hits(&jp).iter().any(|h| h["snippet"].as_str().unwrap().contains("session cookie")));
    let id = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    assert!(!hits(&id).is_empty());
    let path = e.ok(&e.a, &["search", "api/v2/orders"]);
    assert!(!hits(&path).is_empty());
    let short = e.ok(&e.a, &["search", "UI"]);
    assert!(!hits(&short).is_empty(), "2-char query must work via LIKE fallback");
    for q in ["foo* AND \"bar\" NEAR(", "'; DROP TABLE events; --", "100% _x_ \\path", "NOT", "(", "*", "OR AND"] {
        let r = e.ok(&e.a, &["search", q]);
        assert!(r["hits"].is_array(), "query {q:?} must not error");
    }
    // a query with no searchable terms is a usage error, not an FTS crash
    for q in ["\"", "   ", "\"\""] {
        let (code, _) = e.err(&e.a, &["search", q]);
        assert_eq!(code, 2, "query {q:?}");
    }
    // events table still intact after SQL-like query
    assert!(e.sqlite_count("a", "SELECT count(*) FROM events") > 10);
    let sql = e.ok(&e.a, &["search", "DROP TABLE events"]);
    assert!(!hits(&sql).is_empty());
    // all strategies run
    for s in ["word-v1", "trigram-v1", "hybrid-v1", "hybrid-recency-v1"] {
        let r = e.ok(&e.a, &["search", "PostgreSQL", "--strategy", s]);
        assert!(!hits(&r).is_empty(), "strategy {s}");
    }
    let (code, _) = e.err(&e.a, &["search", "x", "--strategy", "bogus"]);
    assert_eq!(code, 2);
    // internal ccmem activity is excluded by default
    let r = e.ok(&e.a, &["search", "ccmem search"]);
    assert!(hits(&r).iter().all(|h| !h["flags"].to_string().contains("ccmem_internal")));
    let r = e.ok(&e.a, &["search", "ccmem search", "--include-internal"]);
    assert!(hits(&r).iter().any(|h| h["flags"].to_string().contains("ccmem_internal")));
    // thinking blocks never indexed (fixture has none in text) and type filter works
    let r = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS", "--type", "tool_error"]);
    assert!(hits(&r).iter().all(|h| h["kind"] == "tool_error"));
    assert!(!hits(&r).is_empty());
    // time filter
    let r = e.ok(&e.a, &["search", "PostgreSQL", "--until", "2026-10-01T23:00:00Z"]);
    assert!(hits(&r).is_empty());
}

// P1-05: bounded output with token/byte limits and provenance.
#[test]
fn p1_05_bounded_output() {
    let e = Env::enrolled();
    let r = e.ok(&e.a, &["search", "PostgreSQL", "--max-tokens", "40", "--limit", "50"]);
    assert!(r["estimated_tokens"].as_u64().unwrap() <= 40, "{r}");
    assert_eq!(r["estimation_method"], "conservative-chars-v1");
    let (code, _) = e.err(&e.a, &["search", "x", "--limit", "500"]);
    assert_eq!(code, 2);
    let r = e.ok(&e.a, &["search", "PostgreSQL"]);
    let h = &hits(&r)[0];
    for k in ["event_id", "session_id", "kind", "timestamp", "source", "source_range", "score", "matched_by"] {
        assert!(!h[k].is_null(), "hit missing {k}: {h}");
    }
    assert!(r["trace_id"].as_str().unwrap().starts_with("trace-"));
    for k in ["freshness", "coverage", "index_generation", "corpus_cutoff"] {
        assert!(!r[k].is_null(), "result missing {k}");
    }
    // read is bounded and gives a cursor when truncated
    let eid = h["event_id"].as_str().unwrap().to_string();
    let eid = eid.as_str();
    let rd = e.ok(&e.a, &["read", "--event", eid, "--around", "2", "--max-tokens", "180"]);
    assert!(rd["estimated_tokens"].as_u64().unwrap() <= 180, "{rd}");
    assert_eq!(rd["truncated"], true, "neighbours dropped to fit");
    let (code, _) = e.err(&e.a, &["read", "--event", eid, "--max-tokens", "10"]);
    assert_eq!(code, 2, "a bound smaller than one event's metadata is a usage error");
    // long event: truncated with a cursor; following the cursor continues the text
    let f = e.session_file(&e.a, "sess-a3");
    let long = format!("LONGEVENT {}", "長い検証テキスト。".repeat(300));
    let o = e.run(&e.a, &["fixture", "append", "--file", f.to_str().unwrap(), "--session", "sess-a3", "--cwd", e.a.to_str().unwrap(), "--base-time", "2026-10-09T00:00:00Z", "--text", &long]);
    assert!(o.status.success());
    let r = e.ok(&e.a, &["search", "LONGEVENT"]);
    let le = hits(&r)[0]["event_id"].as_str().unwrap().to_string();
    let rd = e.ok(&e.a, &["read", "--event", &le, "--max-tokens", "400"]);
    assert!(rd["estimated_tokens"].as_u64().unwrap() <= 400, "{rd}");
    assert_eq!(rd["truncated"], true);
    let c = rd["next_cursor"].as_str().unwrap().to_string();
    let first_len = rd["events"][0]["text"].as_str().unwrap().chars().count();
    let rd2 = e.ok(&e.a, &["read", "--event", &le, "--cursor", &c, "--max-tokens", "400"]);
    assert_eq!(rd2["events"].as_array().unwrap().len(), 1);
    assert_eq!(rd2["events"][0]["text_offset"].as_u64().unwrap() as usize, first_len);
    // session guard
    let (code, _) = e.err(&e.a, &["read", "--event", eid, "--session", "sess-other"]);
    assert_eq!(code, 9);
    // raw read is blocked by default policy
    let (code, _) = e.err(&e.a, &["read", "--event", eid, "--raw"]);
    assert_eq!(code, 4);
    // context bounded
    let cx = e.ok(&e.a, &["context", "--max-tokens", "60"]);
    assert!(cx["estimated_tokens"].as_u64().unwrap() <= 60, "{cx}");
}

// P1-06: incremental sync, idempotency, partial tail, malformed, rewrite.
#[test]
fn p1_06_incremental_partial_rewrite() {
    let e = Env::enrolled();
    let n0 = e.sqlite_count("a", "SELECT count(*) FROM raw_records");
    let s = e.ok(&e.a, &["sync"]);
    assert_eq!(s[0]["records_captured"], 0, "re-sync must be a no-op: {s}");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM raw_records"), n0);
    // malformed line recorded, not fatal
    assert!(e.sqlite_count("a", "SELECT count(*) FROM raw_records WHERE parse_state != 'parsed'") >= 1);
    // complete the partial tail
    let f = e.session_file(&e.a, "sess-a2");
    let mut bytes = std::fs::read(&f).unwrap();
    bytes.extend_from_slice(b" finished\"}}\n");
    std::fs::write(&f, &bytes).unwrap();
    let s = e.ok(&e.a, &["sync"]);
    assert_eq!(s[0]["records_captured"], 1, "{s}");
    assert!(!hits(&e.ok(&e.a, &["search", "partial tail not yet finished", "--no-sync"])).is_empty());
    // append
    let f1 = e.session_file(&e.a, "sess-a1");
    let o = e.run(
        &e.a,
        &[
            "fixture",
            "append",
            "--file",
            f1.to_str().unwrap(),
            "--session",
            "sess-a1",
            "--cwd",
            e.a.to_str().unwrap(),
            "--base-time",
            "2026-10-05T00:00:00Z",
            "--text",
            "新しい決定: キャッシュは Redis を使わない",
            "--text",
            "了解しました",
        ],
    );
    assert!(o.status.success());
    let s = e.ok(&e.a, &["sync"]);
    assert_eq!(s[0]["records_captured"], 2);
    // rewrite: replace the file with different content (same path) -> new generation
    let before = e.sqlite_count("a", "SELECT count(*) FROM raw_records");
    std::fs::write(&f1, b"{\"type\":\"user\",\"sessionId\":\"sess-a1\",\"timestamp\":\"2026-10-06T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"rewritten file content REWRITE_MARK\"}}\n")
        .unwrap();
    let s = e.ok(&e.a, &["sync"]);
    assert_eq!(s[0]["rewrites_detected"], 1, "{s}");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM raw_records"), before + 1, "old records retained");
    assert!(!hits(&e.ok(&e.a, &["search", "REWRITE_MARK", "--no-sync"])).is_empty());
    assert!(!hits(&e.ok(&e.a, &["search", "Redis", "--no-sync"])).is_empty(), "pre-rewrite evidence still searchable");
    assert!(e.sqlite_count("a", "SELECT count(*) FROM source_generations") >= 1);
    let v = e.ok(&e.a, &["verify", "--full"]);
    assert_eq!(v["ok"], true, "{v}");
    // missing source is reported, not data loss
    std::fs::remove_file(&f1).unwrap();
    let s = e.ok(&e.a, &["sync"]);
    assert_eq!(s[0]["missing_sources"], 1);
    assert!(!hits(&e.ok(&e.a, &["search", "REWRITE_MARK", "--no-sync"])).is_empty());
}

// P1-07: crash consistency with failpoints.
#[test]
fn p1_07_crash_failpoints() {
    let mut e = Env::bare();
    e.now = Some("2026-09-30T00:00:00Z".into());
    let store = e.root().join("stores/a");
    e.ok(&e.a, &["init", "--store", store.to_str().unwrap()]);
    e.now = None;
    for fp in ["before_commit", "after_commit"] {
        let o = e.cmd(&e.a, &["--json", "sync"]).env("CCMEM_FAILPOINT", fp).output().unwrap();
        assert!(!o.status.success(), "failpoint {fp} should abort");
    }
    let o = e.cmd(&e.a, &["--json", "sync"]).env("CCMEM_FAILPOINT_ERR", "before_commit").output().unwrap();
    assert!(!o.status.success() || String::from_utf8_lossy(&o.stdout).contains("partial_errors"));
    e.ok(&e.a, &["sync"]);
    e.ok(&e.a, &["sync"]);
    // exactly one raw record per source line, no duplicates, checkpoints consistent
    let dup = e.sqlite_count("a", "SELECT count(*) FROM (SELECT source_id, generation, byte_start, count(*) c FROM raw_records GROUP BY 1,2,3 HAVING c > 1)");
    assert_eq!(dup, 0);
    let expected: i64 = ["sess-a1", "sess-a2", "sess-a3"].iter().map(|s| std::fs::read(e.session_file(&e.a, s)).unwrap().iter().filter(|b| **b == b'\n').count() as i64).sum::<i64>() + 2; // subagent lines
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM raw_records"), expected);
    let v = e.ok(&e.a, &["verify", "--full"]);
    assert_eq!(v["ok"], true, "{v}");
}

// P1-08: concurrent syncs/hooks serialize safely.
#[test]
fn p1_08_concurrency() {
    let mut e = Env::bare();
    e.now = Some("2026-09-30T00:00:00Z".into());
    let store = e.root().join("stores/a");
    e.ok(&e.a, &["init", "--store", store.to_str().unwrap()]);
    e.now = None;
    let mut kids = Vec::new();
    for i in 0..6 {
        let mut c = e.cmd(&e.a, &["--json", if i % 2 == 0 { "sync" } else { "search" }, if i % 2 == 0 { "--dry-run" } else { "認証" }]);
        if i % 3 == 0 {
            c = e.cmd(&e.a, &["--json", "sync"]);
        }
        kids.push(c.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap());
    }
    for k in kids {
        let o = k.wait_with_output().unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        assert!(v["ok"] == true || v["error"]["code"] == "conflict", "unexpected: {v} {}", String::from_utf8_lossy(&o.stderr));
    }
    e.ok(&e.a, &["sync"]);
    let dup = e.sqlite_count("a", "SELECT count(*) FROM (SELECT record_id, count(*) c FROM raw_records GROUP BY 1 HAVING c > 1)");
    assert_eq!(dup, 0);
    let v = e.ok(&e.a, &["verify"]);
    assert_eq!(v["ok"], true, "{v}");
}

// P1-09: hooks: fail-open, unenrolled no-op, bootstrap bounded, installer safety.
#[test]
fn p1_09_hooks() {
    let e = Env::enrolled();
    let tp = e.session_file(&e.a, "sess-a1");
    let input = serde_json::json!({"session_id":"sess-a1","transcript_path":tp,"cwd":e.a,"hook_event_name":"SessionStart","source":"startup"}).to_string();
    let o = e.run_stdin(&e.a, &["hook"], &input);
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let ctx = v["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(ctx.len() <= 10_000);
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    assert!(!ctx.contains(SENT_B));
    // unenrolled cwd: empty output, success, no store created
    let other = e.root().join("elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    let input = serde_json::json!({"session_id":"sess-zz","cwd":other,"hook_event_name":"SessionStart","source":"startup"}).to_string();
    let o = e.run_stdin(&other, &["hook"], &input);
    assert!(o.status.success());
    assert!(o.stdout.is_empty());
    // garbage input fails open
    for bad in ["", "not json", "{\"hook_event_name\":42}", &"x".repeat(100_000)] {
        let o = e.run_stdin(&e.a, &["hook"], bad);
        assert!(o.status.success(), "hook must fail open on {:?}", &bad[..bad.len().min(20)]);
    }
    // internal worker recursion guard
    let o = {
        use std::io::Write;
        let mut c = e.cmd(&e.a, &["hook"]);
        c.env("CCMEM_INTERNAL_WORKER", "1").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        let mut ch = c.spawn().unwrap();
        ch.stdin.take().unwrap().write_all(serde_json::json!({"session_id":"sess-a1","cwd":e.a,"hook_event_name":"SessionStart","source":"startup"}).to_string().as_bytes()).unwrap();
        ch.wait_with_output().unwrap()
    };
    assert!(o.stdout.is_empty());
    // compact source gives compact mode; resume after injection gives compact too
    let input = serde_json::json!({"session_id":"sess-a1","cwd":e.a,"hook_event_name":"SessionStart","source":"compact"}).to_string();
    let o = e.run_stdin(&e.a, &["hook"], &input);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(v["hookSpecificOutput"]["additionalContext"].as_str().unwrap().len() <= ctx.len());
    // Stop hook triggers bounded sync and records observation metadata only
    let f = e.session_file(&e.a, "sess-a1");
    let o = e.run(
        &e.a,
        &["fixture", "append", "--file", f.to_str().unwrap(), "--session", "sess-a1", "--cwd", e.a.to_str().unwrap(), "--base-time", "2026-10-07T00:00:00Z", "--text", "STOP_HOOK_MARK を記録"],
    );
    assert!(o.status.success());
    let input = serde_json::json!({"session_id":"sess-a1","transcript_path":f,"cwd":e.a,"hook_event_name":"Stop","last_assistant_message":"secret-ish reply"}).to_string();
    let o = e.run_stdin(&e.a, &["hook"], &input);
    assert!(o.status.success());
    assert!(!hits(&e.ok(&e.a, &["search", "STOP_HOOK_MARK", "--no-sync"])).is_empty(), "Stop hook should sync");
    let c = rusqlite::Connection::open(e.root().join("stores/a/memory.sqlite3")).unwrap();
    let n: i64 = c.query_row("SELECT count(*) FROM hook_observations WHERE payload LIKE '%secret-ish%'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0, "hook content is not stored by default");
    // transcript path outside Claude roots is never read
    let evil = e.root().join("evil.jsonl");
    std::fs::write(
        &evil,
        format!("{{\"type\":\"user\",\"sessionId\":\"sess-ev\",\"cwd\":\"{}\",\"timestamp\":\"2026-10-08T00:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"EVIL_MARK\"}}}}\n", e.a.display()),
    )
    .unwrap();
    let input = serde_json::json!({"session_id":"sess-ev","transcript_path":evil,"cwd":e.a,"hook_event_name":"Stop"}).to_string();
    let o = e.run_stdin(&e.a, &["hook"], &input);
    assert!(o.status.success());
    assert!(hits(&e.ok(&e.a, &["search", "EVIL_MARK", "--no-sync"])).is_empty());
}

#[test]
fn p1_09b_hooks_installer() {
    let e = Env::enrolled();
    let settings = e.claude.join("settings.json");
    let original = serde_json::json!({"theme":"dark","permissions":{"allow":["Read"]},"hooks":{"Stop":[{"matcher":"","hooks":[{"type":"command","command":"echo other"}]}]}});
    std::fs::write(&settings, serde_json::to_string_pretty(&original).unwrap()).unwrap();
    let before = std::fs::read(&settings).unwrap();
    let plan = e.ok(&e.a, &["hooks", "install", "--dry-run"]);
    assert_eq!(std::fs::read(&settings).unwrap(), before, "dry-run must not write");
    assert!(plan.to_string().contains("SessionStart"));
    e.ok(&e.a, &["hooks", "install"]);
    let after: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(after["theme"], "dark");
    assert_eq!(after["permissions"], original["permissions"]);
    assert_eq!(after["hooks"]["Stop"].as_array().unwrap().len(), 2, "unrelated Stop hook preserved");
    let cmd = after["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap();
    assert!(cmd.contains("--home") && cmd.ends_with(" hook"));
    // idempotent
    e.ok(&e.a, &["hooks", "install"]);
    let again: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(after, again);
    let st = e.ok(&e.a, &["hooks", "status"]);
    assert!(st.to_string().contains("settings.json"));
    // uninstall restores exactly the original structure
    e.ok(&e.a, &["hooks", "uninstall"]);
    let restored: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(restored, original);
    // invalid JSON: refuse without modification
    std::fs::write(&settings, b"{ invalid").unwrap();
    let (code, _) = e.err(&e.a, &["hooks", "install"]);
    assert_eq!(code, 6);
    assert_eq!(std::fs::read(&settings).unwrap(), b"{ invalid");
    // symlinked settings refused
    std::fs::remove_file(&settings).unwrap();
    let real = e.root().join("real-settings.json");
    std::fs::write(&real, b"{}").unwrap();
    std::os::unix::fs::symlink(&real, &settings).unwrap();
    let (code, _) = e.err(&e.a, &["hooks", "install"]);
    assert_eq!(code, 6);
    assert_eq!(std::fs::read(&real).unwrap(), b"{}");
    // explicit settings path (project-local style) with no prior file
    let explicit = e.root().join("proj-settings.local.json");
    e.ok(&e.a, &["hooks", "install", "--settings", explicit.to_str().unwrap()]);
    assert!(explicit.exists());
    e.ok(&e.a, &["hooks", "uninstall", "--settings", explicit.to_str().unwrap()]);
}

// P1-10: scheduler LaunchAgent rendering and owned-file safety (never loads in tests).
#[test]
fn p1_10_scheduler() {
    let e = Env::enrolled();
    let plan = e.ok(&e.a, &["scheduler", "install", "--dry-run"]);
    let plist = plan["plist"].as_str().unwrap();
    assert!(plist.contains("StartCalendarInterval") && !plist.contains("KeepAlive"));
    assert!(plist.contains("<string>maintenance</string>"));
    let la = e.home.join("Library/LaunchAgents");
    assert!(!la.join("dev.ccmem.maintenance.plist").exists());
    let tmp = e.root().join("lint.plist");
    std::fs::write(&tmp, plist).unwrap();
    let lint = std::process::Command::new("/usr/bin/plutil").arg("-lint").arg(&tmp).output();
    if let Ok(l) = lint {
        assert!(l.status.success(), "plutil -lint failed: {}", String::from_utf8_lossy(&l.stdout));
    }
    e.ok(&e.a, &["scheduler", "install", "--no-load"]);
    let p = la.join("dev.ccmem.maintenance.plist");
    assert!(p.exists());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o077, 0);
    e.ok(&e.a, &["scheduler", "uninstall", "--dry-run"]);
    assert!(p.exists());
    let log = e.root().join("launchctl.log");
    assert!(!log.exists(), "--no-load must not call launchctl");
    e.ok(&e.a, &["scheduler", "uninstall"]);
    assert!(!p.exists());
    assert!(!log.exists(), "agent was never loaded, so no bootout");
    // load path uses the (fake) launchctl with gui/<uid> bootstrap
    e.ok(&e.a, &["scheduler", "install"]);
    let l = std::fs::read_to_string(&log).unwrap();
    assert!(l.contains("bootstrap gui/"), "{l}");
    e.ok(&e.a, &["scheduler", "uninstall"]);
    assert!(std::fs::read_to_string(&log).unwrap().contains("bootout gui/"));
    e.ok(&e.a, &["scheduler", "install", "--no-load"]);
    // modified plist is not owned anymore -> conflict on uninstall
    std::fs::write(&p, b"<plist>user edit</plist>").unwrap();
    let (code, _) = e.err(&e.a, &["scheduler", "uninstall"]);
    assert_eq!(code, 6);
    assert!(p.exists(), "never delete a non-owned file");
}

// P1-11: maintenance, status, doctor, verify, remember/feedback.
#[test]
fn p1_11_ops() {
    let e = Env::enrolled();
    let m = e.ok(&e.a, &["maintenance"]);
    assert!(m.to_string().contains("project"), "{m}");
    let st = e.ok(&e.a, &["status"]);
    assert_eq!(st["model_automation_enabled"], false);
    let d = e.ok(&e.a, &["doctor"]);
    assert!(d["checks"].as_array().unwrap().len() >= 8);
    let r = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    let eid = hits(&r)[0]["event_id"].as_str().unwrap().to_string();
    let rem = e.ok(&e.a, &["remember", "--text", "タイムアウトは 30 秒", "--source", &eid, "--topic", "auth"]);
    assert_eq!(rem["status"], "candidate");
    let (code, _) = e.err(&e.a, &["remember", "--text", "no evidence", "--source", "evt-doesnotexist"]);
    assert_eq!(code, 9);
    let cx = e.ok(&e.a, &["context", "--topic", "auth"]);
    assert!(cx["text"].as_str().unwrap().contains("タイムアウトは 30 秒"));
    let tr = r["trace_id"].as_str().unwrap();
    let fb = e.ok(&e.a, &["feedback", "--trace", tr, "--rating", "useful", "--reason", "contains secret text"]);
    assert_eq!(fb["ops_updated"], 1);
    assert_eq!(fb["reason_text_stored"], false);
    let (code, _) = e.err(&e.a, &["feedback", "--trace", "trace-nope", "--rating", "useful"]);
    assert_eq!(code, 9);
    // query text not stored by default
    let n = e.sqlite_count("a", "SELECT count(*) FROM retrieval_ops WHERE query_text IS NOT NULL");
    assert_eq!(n, 0);
    // disable stops collection; remove keeps data
    e.ok(&e.a, &["projects", "disable"]);
    let s = e.ok(&e.a, &["sync"]);
    assert_eq!(s[0]["freshness"], "project_disabled");
    let (code, _) = e.err(&e.a, &["projects", "remove"]);
    assert_eq!(code, 10);
    e.ok(&e.a, &["projects", "remove", "--yes"]);
    assert!(e.root().join("stores/a/memory.sqlite3").exists());
    let (code, _) = e.err(&e.a, &["status"]);
    assert_eq!(code, 3);
}

#[test]
fn envelope_and_help() {
    let e = Env::bare();
    let o = e.run(&e.a, &["--help"]);
    assert!(o.status.success());
    let o = e.run(&e.a, &["--json", "nonexistent-cmd"]);
    assert_eq!(o.status.code(), Some(2));
    let v = e.ok(&e.a, &["projects", "list"]);
    assert!(v.as_array().unwrap().is_empty());
    // read-only commands on an empty root do not create state
    assert!(!e.data.join("registry.sqlite3").exists());
    let v = e.ok(&e.a, &["config", "show"]);
    assert_eq!(v["budget"]["automation_enabled"], false);
}

// P1-11 (telemetry): stats/usage/search-history distinguish observed, estimated, unknown;
// streamed duplicate usage (same message id + request id) is counted once.
#[test]
fn p1_12_analytics() {
    let e = Env::enrolled();
    let f = e.session_file(&e.a, "sess-a3");
    let cwd = e.a.to_str().unwrap();
    let mk = |uuid: &str, usage: bool| {
        let mut m = serde_json::json!({"id":"msg-stream-1","role":"assistant","model":"claude-synthetic-1","content":[{"type":"text","text":format!("streamed part {uuid}")}]});
        if usage {
            m["usage"] = serde_json::json!({"input_tokens":1000,"output_tokens":77});
        }
        serde_json::json!({"type":"assistant","uuid":uuid,"sessionId":"sess-a3","cwd":cwd,"timestamp":"2026-10-05T00:00:00.000Z","requestId":"req-stream-1","message":m}).to_string()
    };
    let mut body = String::new();
    for (u, us) in [("u-s1", true), ("u-s2", true), ("u-s3", false)] {
        body.push_str(&mk(u, us));
        body.push('\n');
    }
    use std::io::Write;
    std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(body.as_bytes()).unwrap();
    e.ok(&e.a, &["sync"]);
    let r = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    e.ok(&e.a, &["search", "zzzznotpresentzzzz"]);
    e.ok(&e.a, &["feedback", "--trace", r["trace_id"].as_str().unwrap(), "--rating", "useful"]);

    let u = e.ok(&e.a, &["usage", "--since", "2026-10-05", "--until", "2026-10-06"]);
    let pm = u["interactive_observed"]["per_model"].as_array().unwrap();
    assert_eq!(pm.len(), 1, "{u}");
    assert_eq!(pm[0]["observations"], 1, "streamed duplicates must be one observation: {u}");
    assert_eq!(pm[0]["input_tokens"]["observed_sum"], 1000);
    assert_eq!(pm[0]["output_tokens"]["observed_sum"], 77);
    // fields absent in the provider record are null with a missing count, never 0
    assert!(pm[0]["cache_read_tokens"]["observed_sum"].is_null(), "{u}");
    assert_eq!(pm[0]["cache_read_tokens"]["missing_observations"], 1);
    assert_eq!(u["interactive_observed"]["coverage"]["assistant_events"], 3);
    assert_eq!(u["interactive_observed"]["coverage"]["assistant_events_without_own_usage_row"], 2);
    assert_eq!(u["background_jobs"]["ledger"], "absent");
    // full window: estimated retrieval output is reported separately from observed usage
    let u = e.ok(&e.a, &["usage"]);
    assert!(u["estimated"]["retrieval_output"]["ops"].as_i64().unwrap() >= 2);
    assert_eq!(u["estimated"]["method"], "conservative-chars-v1");

    let s = e.ok(&e.a, &["stats"]);
    assert!(s["capture"]["raw_records"].as_i64().unwrap() > 10);
    assert_eq!(s["retrieval"]["zero_result_searches"], 1, "{s}");
    assert_eq!(s["retrieval"]["feedback_by_rating"]["useful"], 1);
    assert!(s["sync"]["wall_ms"]["n"].as_i64().unwrap() >= 2);
    assert!(!s.to_string().contains(SENT_B));

    let h = e.ok(&e.a, &["search-history", "--command", "search", "--limit", "5"]);
    let ops = h["ops"].as_array().unwrap();
    assert_eq!(ops.len(), 2);
    assert!(ops.iter().all(|o| o["query_text"].is_null()), "query text not stored by default");
    assert!(ops.iter().any(|o| o["feedback"] == serde_json::json!(["useful"])));
    let (code, _) = e.err(&e.a, &["search-history", "--limit", "0"]);
    assert_eq!(code, 2);
    let (code, _) = e.err(&e.a, &["usage", "--since", "not-a-date"]);
    assert_eq!(code, 2);
    // B's history is not visible from A
    let hb = e.ok(&e.b, &["search-history"]);
    assert_eq!(hb["ops"].as_array().unwrap().len(), 0);
}
