//! Regressions from the 2026-12-28 pilot smoke test (docs/PRODUCTION_READINESS.md).
//!
//! The live Claude Code v2.1.358 transcripts differ from the synthetic fixtures:
//! the transcript file is created only after SessionStart/UserPromptSubmit hooks,
//! it starts with timestamp-less metadata lines, and agents run ccmem inside
//! compound shell commands. These tests replay those shapes.
mod common;
use common::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const DECISION: &str = "テスト用の在庫管理システムでは、DB移行後に価格カラムをprice_cents_v9に変更した。旧カラムは移行前の価格を保持しているため、集計には使用しないこと。";

fn hook(e: &Env, cwd: &Path, sid: &str, tp: &Path, event: &str) {
    let input = json!({"session_id":sid,"transcript_path":tp,"cwd":cwd,"hook_event_name":event,"source":"startup","prompt":"x"}).to_string();
    let o = e.run_stdin(cwd, &["hook"], &input);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

/// Live-shaped transcript: ts-less header lines, then timestamped records.
fn live_lines(sid: &str, cwd: &Path, records: &[Value]) -> String {
    let mut s = String::new();
    for h in [
        json!({"type":"last-prompt","leafUuid":"00000000-0000-0000-0000-000000000000","sessionId":sid}),
        json!({"type":"mode","mode":"normal","sessionId":sid}),
        json!({"type":"permission-mode","permissionMode":"auto","sessionId":sid}),
        json!({"type":"api-request-route","provider":"customEndpoint","credential":"token","sessionId":sid}),
    ] {
        s.push_str(&h.to_string());
        s.push('\n');
    }
    for (i, r) in records.iter().enumerate() {
        let mut r = r.clone();
        let o = r.as_object_mut().unwrap();
        o.insert("uuid".into(), json!(format!("{sid}-u{i}")));
        o.insert("sessionId".into(), json!(sid));
        o.insert("cwd".into(), json!(cwd));
        o.insert("version".into(), json!("2.1.358"));
        o.insert("timestamp".into(), json!(format!("2026-10-10T00:00:{:02}.000Z", i + 1)));
        s.push_str(&r.to_string());
        s.push('\n');
    }
    s
}

fn user(text: &str) -> Value {
    json!({"type":"user","message":{"role":"user","content":text},"origin":{"kind":"human"},"promptSource":"typed"})
}
fn assistant(text: &str) -> Value {
    json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":text}]}})
}
fn tool_use(id: &str, cmd: &str) -> Value {
    json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":cmd,"description":"search"}}]}})
}
fn tool_result(id: &str, out: &str) -> Value {
    json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":out}]}})
}

fn write(p: &PathBuf, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

/// Search as a live Claude Code tool subprocess of session `sid` (JIT sync on).
fn search_as(e: &Env, cwd: &Path, sid: Option<&str>, q: &str) -> Value {
    let mut c = e.cmd(cwd, &["--json", "search", q, "--limit", "10"]);
    if let Some(s) = sid {
        c.env("CLAUDECODE", "1").env("CLAUDE_CODE_SESSION_ID", s);
    }
    let o = c.output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&o.stderr)));
    assert_eq!(v["ok"], true, "{v}");
    v["data"].clone()
}

/// Search with the shipped defaults (limit, token budget, strategy).
fn search_default(e: &Env, cwd: &Path, sid: &str, q: &str) -> Value {
    let o = e.cmd(cwd, &["--json", "search", q]).env("CLAUDECODE", "1").env("CLAUDE_CODE_SESSION_ID", sid).output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&o.stderr)));
    assert_eq!(v["ok"], true, "{v}");
    v["data"].clone()
}

fn system_recap(text: &str) -> Value {
    json!({"type":"system","subtype":"away_summary","isMeta":true,"content":text})
}

fn rank_of(v: &Value, sid: &str, kind: &str) -> Option<usize> {
    hits(v).iter().position(|h| h["session_id"] == sid && h["kind"] == kind).map(|i| i + 1)
}

/// Session A's transcript appears only after its first hooks and it never reaches Stop.
/// A later session's query-time sync must still discover, capture and retrieve it.
#[test]
fn unregistered_transcript_is_recovered_by_query_time_sync() {
    let e = Env::enrolled();
    let tp_a = e.session_file(&e.a, "sess-live-a");
    assert!(!tp_a.exists());
    hook(&e, &e.a, "sess-live-a", &tp_a, "SessionStart");
    hook(&e, &e.a, "sess-live-a", &tp_a, "UserPromptSubmit");
    write(&tp_a, &live_lines("sess-live-a", &e.a, &[user(DECISION), assistant("了解しました。price_cents_v9 を使います。")]));
    // Same identifier in an unrelated project must stay out of project A.
    let tp_b = e.session_file(&e.b, "sess-live-other");
    write(&tp_b, &live_lines("sess-live-other", &e.b, &[user("別案件: price_cents_v9 は無関係 UNRELATED_MARK")]));

    // No Stop / SessionEnd for A. Session B (A's sibling) searches with JIT sync.
    let v = search_as(&e, &e.a, Some("sess-live-b"), "price_cents_v9");
    assert_eq!(rank_of(&v, "sess-live-a", "user_prompt"), Some(1), "exact identifier: {v}");
    for q in ["在庫管理", "価格", "集計", "旧カラム", "価格カラム 移行 在庫"] {
        let v = search_as(&e, &e.a, Some("sess-live-b"), q);
        let r = rank_of(&v, "sess-live-a", "user_prompt");
        assert!(matches!(r, Some(1..=5)), "query {q:?} rank {r:?}: {v}");
    }
    assert!(hits(&v).iter().all(|h| h["session_id"] != "sess-live-other"));
    assert!(hits(&search_as(&e, &e.a, None, "UNRELATED_MARK")).is_empty());

    // Captured exactly once; header lines are captured, not reported as pre-enrollment gaps.
    let n = e.sqlite_count("a", "SELECT count(*) FROM events WHERE kind='user_prompt' AND text LIKE '%price_cents_v9に変更%'");
    assert_eq!(n, 1);
    let gaps = e.sqlite_count("a", "SELECT count(*) FROM source_gaps g JOIN sources s USING(source_id) WHERE s.session_id='sess-live-a'");
    assert_eq!(gaps, 0);
    let foreign = e.sqlite_count("a", "SELECT count(*) FROM sources WHERE session_id='sess-live-other'");
    assert_eq!(foreign, 0, "unrelated project's transcript registered in project A");
    // A repeat sync does not duplicate.
    e.ok(&e.a, &["sync"]);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%price_cents_v9に変更%' AND kind='user_prompt'"), 1);
}

/// Compound shell commands that run ccmem, their output, and the current question
/// must not be returned as historical memory.
#[test]
fn ccmem_compound_commands_and_current_turn_are_excluded() {
    let e = Env::enrolled();
    let tp_a = e.session_file(&e.a, "sess-hist");
    write(&tp_a, &live_lines("sess-hist", &e.a, &[user(DECISION)]));
    let tp_b = e.session_file(&e.a, "sess-now");
    write(
        &tp_b,
        &live_lines(
            "sess-now",
            &e.a,
            &[
                tool_use("toolu_1", "cd /tmp && ccmem search \"price_cents_v9\" --limit 5"),
                tool_result("toolu_1", "0 hits for price_cents_v9 在庫管理"),
                tool_use("toolu_2", "for q in 在庫 集計; do ccmem search \"$q\"; done"),
                tool_result("toolu_2", "price_cents_v9 在庫管理 見つかりません"),
                assistant("price_cents_v9 の記録は見つかりませんでした。"),
                user("在庫管理の price_cents_v9 について、何を使うべきでしたか？"),
            ],
        ),
    );
    let v = search_as(&e, &e.a, Some("sess-now"), "price_cents_v9");
    // The earlier "not found" reply follows a CCMEM call, so it is retrieval_derived and
    // ranks below the original statement.
    assert_eq!(rank_of(&v, "sess-hist", "user_prompt"), Some(1), "{v}");
    for h in hits(&v) {
        assert_ne!(h["kind"], "tool_use", "{h}");
        assert_ne!(h["kind"], "tool_result", "{h}");
        assert!(!(h["session_id"] == "sess-now" && h["kind"] == "user_prompt"), "current question returned: {h}");
    }
    assert!(v["excluded_current_turn"].as_u64().unwrap() >= 1, "{v}");
    let internal = e.sqlite_count("a", "SELECT count(*) FROM tool_uses WHERE tool_use_id IN ('toolu_1','toolu_2') AND is_ccmem=1");
    assert_eq!(internal, 2);

    // Stores written by older binaries had is_ccmem=0 for these; rebuild reclassifies them.
    {
        let c = rusqlite::Connection::open(e.root().join("stores/a/memory.sqlite3")).unwrap();
        c.execute_batch("UPDATE tool_uses SET is_ccmem=0 WHERE tool_use_id IN ('toolu_1','toolu_2'); UPDATE events SET internal=0 WHERE session_id='sess-now';").unwrap();
    }
    // Dry run previews the exact count and changes nothing.
    let d = e.ok(&e.a, &["rebuild", "--dry-run"]);
    let would = d["would_reclassify_internal"].as_u64().unwrap();
    assert!(would >= 4, "{d}");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM tool_uses WHERE tool_use_id IN ('toolu_1','toolu_2') AND is_ccmem=1"), 0);
    let r = e.ok(&e.a, &["rebuild"]);
    assert_eq!(r["internal_reclassified"].as_u64().unwrap(), would, "{r}");
    assert_eq!(r["index_generation"], d["next_index_generation"], "{r} {d}");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM tool_uses WHERE tool_use_id IN ('toolu_1','toolu_2') AND is_ccmem=1"), 2);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE session_id='sess-now' AND kind IN ('tool_use','tool_result') AND internal=0"), 0);
}

/// The live failure (2026-12-28): the original decision ranked #9 behind recaps, the
/// assistant's answer after a retrieval, acknowledgments and ccmem tool traffic, so the
/// default bounded search (limit 5, 1500 tokens) never showed it.
#[test]
fn live_ranking_original_decision_within_default_budget() {
    let e = Env::enrolled();
    let ack = "了解しました。今後の集計では price_cents_v9 を使用し、旧カラムは使いません。";
    let restated = "念のため再確認: 在庫管理の価格は price_cents_v9 を正とし、旧カラムは集計に使わない方針で確定です。";
    // Session 1: the original decision, an acknowledgment, a recap, a restatement.
    let tp1 = e.session_file(&e.a, "sess-decide");
    write(
        &tp1,
        &live_lines(
            "sess-decide",
            &e.a,
            &[
                user(DECISION),
                assistant(ack),
                system_recap("Recap: ユーザーは在庫管理システムの価格カラムを price_cents_v9 に変更したと共有し、旧カラムを集計に使わないよう指示した。"),
                user(restated),
                assistant(ack),
            ],
        ),
    );
    // Session 2: an earlier retrieval session (question, compound ccmem command, its output,
    // the answer built from it, another recap).
    let tp2 = e.session_file(&e.a, "sess-recall");
    write(
        &tp2,
        &live_lines(
            "sess-recall",
            &e.a,
            &[
                user("在庫管理の価格カラムは何に変わったんでしたっけ？"),
                tool_use("toolu_r1", "cd /repo && ccmem search \"price_cents_v9\" && ccmem search 価格カラム"),
                tool_result("toolu_r1", &format!("{{\"hits\":[{{\"snippet\":\"{DECISION}\"}}]}}")),
                assistant("記録によると、価格カラムは price_cents_v9 に変更済みで、旧カラムは集計に使わない決定です。"),
                system_recap("Recap: price_cents_v9 への変更を CCMEM から確認し、ユーザーに回答した。"),
            ],
        ),
    );
    // Session 3: the current question.
    let tp3 = e.session_file(&e.a, "sess-ask");
    write(&tp3, &live_lines("sess-ask", &e.a, &[user("price_cents_v9 に変えた理由と、旧カラムの扱いを教えて")]));

    let v = search_default(&e, &e.a, "sess-ask", "price_cents_v9");
    assert_eq!(v["strategy"], "hybrid-evidence-v1");
    let hs = hits(&v);
    assert!(!hs.is_empty() && hs.len() <= 5, "{v}");
    assert!(v["estimated_tokens"].as_u64().unwrap() <= 1500);
    let orig = hs.iter().position(|h| h["snippet"].as_str().unwrap().contains("DB移行後に価格カラムを")).map(|i| i + 1);
    // Both the original and the newer restatement are primary decisions; either may lead.
    assert!(matches!(orig, Some(1..=2)), "original decision within the default result: {v}");
    assert_eq!(hs[0]["evidence"], "user_statement", "{v}");
    assert!(hs.iter().any(|h| h["snippet"].as_str().unwrap().contains("念のため再確認")), "restatement (primary) in default budget: {v}");
    for h in &hs {
        assert_ne!(h["kind"], "tool_use", "{h}");
        assert_ne!(h["kind"], "tool_result", "{h}");
        assert_ne!(h["session_id"], "sess-ask", "current question returned: {h}");
    }
    // Every primary statement outranks every recap and every retrieval-derived reply.
    let pos = |class: &str| hs.iter().enumerate().filter(|(_, h)| h["evidence"] == class).map(|(i, _)| i).collect::<Vec<_>>();
    let primary = pos("user_statement");
    for c in ["generated_summary", "retrieval_derived"] {
        for p in pos(c) {
            assert!(primary.iter().all(|q| *q < p), "{c} at {p} above a primary statement: {v}");
        }
    }
    // The two identical acknowledgments collapse into one hit.
    let acks: Vec<_> = hs.iter().filter(|h| h["snippet"].as_str().unwrap().starts_with("了解しました")).collect();
    assert!(acks.len() <= 1, "{v}");
    if let Some(a) = acks.first() {
        assert_eq!(a["similar_event_ids"].as_array().map(|x| x.len()), Some(1), "{a}");
    }
    // Full list: classes are labelled.
    let all = search_as(&e, &e.a, Some("sess-ask"), "price_cents_v9");
    let class_of = |needle: &str| hits(&all).iter().find(|h| h["snippet"].as_str().unwrap().contains(needle)).map(|h| h["evidence"].clone());
    assert_eq!(class_of("記録によると"), Some(json!("retrieval_derived")), "{all}");
    assert_eq!(class_of("Recap: ユーザーは"), Some(json!("generated_summary")), "{all}");

    // Japanese natural-language queries reach a primary statement within the default budget.
    for q in ["価格カラムを変更した", "旧カラムを集計に使わない", "在庫管理 価格 変更"] {
        let v = search_default(&e, &e.a, "sess-ask", q);
        let first_primary = hits(&v).iter().position(|h| h["evidence"] == "user_statement").map(|i| i + 1);
        assert!(matches!(first_primary, Some(1..=2)), "query {q:?}: {v}");
    }
    // hybrid-v1 is unchanged and still selectable (replay baseline).
    let o = e.cmd(&e.a, &["--json", "search", "price_cents_v9", "--strategy", "hybrid-v1", "--no-sync"]).output().unwrap();
    let b: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(hits(&b["data"]).iter().all(|h| h.get("evidence").is_none()), "{b}");
}

fn headers(sid: &str) -> String {
    live_lines(sid, Path::new("/"), &[])
}

fn rec(sid: &str, cwd: &Path, i: usize, ts: &str, v: Value) -> String {
    let mut v = v;
    let o = v.as_object_mut().unwrap();
    o.insert("uuid".into(), json!(format!("{sid}-x{i}")));
    o.insert("sessionId".into(), json!(sid));
    o.insert("cwd".into(), json!(cwd));
    o.insert("timestamp".into(), json!(ts));
    format!("{v}\n")
}

fn append(p: &PathBuf, s: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new().append(true).open(p).unwrap().write_all(s.as_bytes()).unwrap();
}

fn gaps_of(e: &Env, sid: &str) -> i64 {
    e.sqlite_count("a", &format!("SELECT count(*) FROM source_gaps g JOIN sources s USING(source_id) WHERE s.session_id='{sid}'"))
}

/// A transcript that so far holds only the ts-less header lines (the state right after the
/// first prompt) is neither gapped nor lost: the lines wait for the first timestamp.
#[test]
fn header_only_transcript_is_held_then_captured() {
    let e = Env::enrolled();
    let tp = e.session_file(&e.a, "sess-hdr");
    write(&tp, &headers("sess-hdr"));
    e.ok(&e.a, &["sync"]);
    assert_eq!(gaps_of(&e, "sess-hdr"), 0);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM raw_records r JOIN sources s USING(source_id) WHERE s.session_id='sess-hdr'"), 0);
    append(&tp, &rec("sess-hdr", &e.a, 1, "2026-10-10T00:00:01.000Z", user("HDR_MARK 決定事項です")));
    e.ok(&e.a, &["sync"]);
    e.ok(&e.a, &["sync"]);
    assert_eq!(gaps_of(&e, "sess-hdr"), 0);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM raw_records r JOIN sources s USING(source_id) WHERE s.session_id='sess-hdr'"), 5);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%HDR_MARK%'"), 1);
}

/// A resumed pre-enrollment session: its ts-less `summary` line and its old records are not
/// captured (no unauthorized backfill); records after the floor are.
#[test]
fn pre_enrollment_summary_and_records_are_not_captured() {
    let e = Env::enrolled();
    let tp = e.session_file(&e.a, "sess-resumed");
    let mut s = String::new();
    s.push_str(&json!({"type":"summary","summary":"PRE_SECRET 以前のセッションの要約","leafUuid":"l1"}).to_string());
    s.push('\n');
    s.push_str(&headers("sess-resumed"));
    s.push_str(&rec("sess-resumed", &e.a, 1, "2026-09-01T00:00:00.000Z", user("PRE_OLD 登録前の発言")));
    s.push_str(&rec("sess-resumed", &e.a, 2, "2026-10-10T00:00:01.000Z", user("POST_NEW 登録後の発言")));
    write(&tp, &s);
    e.ok(&e.a, &["sync"]);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%PRE_SECRET%' OR text LIKE '%PRE_OLD%'"), 0);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM raw_records WHERE CAST(raw_bytes AS TEXT) LIKE '%PRE_SECRET%' OR CAST(raw_bytes AS TEXT) LIKE '%PRE_OLD%'"), 0);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%POST_NEW%'"), 1);
    assert!(gaps_of(&e, "sess-resumed") >= 1);
}

/// Metadata lines without timestamps are held only up to a bound, then gapped.
#[test]
fn undecided_metadata_hold_is_bounded() {
    let e = Env::enrolled();
    let tp = e.session_file(&e.a, "sess-many");
    // Registered by its hooks (transcript_path) before any line carries a cwd.
    hook(&e, &e.a, "sess-many", &tp, "SessionStart");
    let mut s = String::new();
    for i in 0..40 {
        s.push_str(&json!({"type":"mode","mode":"normal","sessionId":"sess-many","n":i}).to_string());
        s.push('\n');
    }
    write(&tp, &s);
    hook(&e, &e.a, "sess-many", &tp, "Stop");
    let committed = e.sqlite_count("a", "SELECT committed_offset FROM sources WHERE session_id='sess-many'");
    assert_eq!(committed as usize, s.len(), "beyond the bound the lines are gapped, not held");
    assert_eq!(gaps_of(&e, "sess-many"), 1);
    append(&tp, &rec("sess-many", &e.a, 1, "2026-10-10T00:00:01.000Z", user("MANY_MARK")));
    e.ok(&e.a, &["sync"]);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%MANY_MARK%'"), 1);
}

/// Ctrl+C / terminal closure leaves a partial last line; it is captured once when completed.
#[test]
fn interrupted_partial_line_is_captured_once() {
    let e = Env::enrolled();
    let tp = e.session_file(&e.a, "sess-int");
    let full = rec("sess-int", &e.a, 2, "2026-10-10T00:00:02.000Z", assistant("INT_MARK 途中で中断された応答"));
    let (head, tail) = full.split_at(full.len() / 2);
    write(&tp, &format!("{}{}{head}", headers("sess-int"), rec("sess-int", &e.a, 1, "2026-10-10T00:00:01.000Z", user("INT_Q 質問"))));
    let r = e.ok(&e.a, &["sync"]);
    assert!(r.to_string().contains("partial"), "{r}");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%INT_Q%'"), 1);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%INT_MARK%'"), 0);
    append(&tp, tail);
    e.ok(&e.a, &["sync"]);
    e.ok(&e.a, &["sync"]);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%INT_MARK%'"), 1);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%INT_Q%'"), 1);
    assert_eq!(gaps_of(&e, "sess-int"), 0);
}

/// Concurrent sessions written while several syncs (hooks + queries) run at once:
/// every record is captured exactly once.
#[test]
fn concurrent_sessions_and_syncs_capture_exactly_once() {
    let e = Env::enrolled();
    let n = 60;
    let sids = ["sess-c1", "sess-c2", "sess-c3"];
    let paths: Vec<PathBuf> = sids.iter().map(|s| e.session_file(&e.a, s)).collect();
    for (s, p) in sids.iter().zip(&paths) {
        write(p, &headers(s));
    }
    std::thread::scope(|sc| {
        let writer = sc.spawn(|| {
            for i in 0..n {
                for (s, p) in sids.iter().zip(&paths) {
                    append(p, &rec(s, &e.a, i, &format!("2026-10-10T00:{:02}:{:02}.000Z", i / 60, i % 60), user(&format!("CONC_{s}_{i} 並行"))));
                }
                if i % 10 == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        });
        let syncers: Vec<_> = (0..4)
            .map(|k| {
                let e = &e;
                sc.spawn(move || {
                    for _ in 0..4 {
                        let o = if k % 2 == 0 { e.run(&e.a, &["--json", "sync"]) } else { e.cmd(&e.a, &["--json", "search", "並行", "--limit", "1"]).output().unwrap() };
                        // A sync may lose the store lock to another one; that is reported, never corrupting.
                        let _ = o;
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for s in syncers {
            s.join().unwrap();
        }
    });
    e.ok(&e.a, &["sync"]);
    for s in sids {
        let c = e.sqlite_count("a", &format!("SELECT count(*) FROM events WHERE kind='user_prompt' AND text LIKE 'CONC_{s}_%'"));
        assert_eq!(c, n as i64, "{s}");
        let d = e.sqlite_count("a", &format!("SELECT count(*) FROM (SELECT text FROM events WHERE text LIKE 'CONC_{s}_%' GROUP BY text HAVING count(*) > 1)"));
        assert_eq!(d, 0, "{s} duplicated");
        assert_eq!(gaps_of(&e, s), 0, "{s}");
    }
    let v = e.ok(&e.a, &["verify"]);
    assert!(!v.to_string().contains("\"fail\""), "{v}");
}

/// A session started in a subdirectory of the project is discovered by scoped (hook/query)
/// discovery; a sibling directory whose name merely shares the prefix is not captured.
#[test]
fn nested_cwd_discovered_sibling_prefix_excluded() {
    let e = Env::enrolled();
    let sub = e.a.join("svc/api");
    std::fs::create_dir_all(&sub).unwrap();
    let sibling = e.a.parent().unwrap().join(format!("{}-old", e.a.file_name().unwrap().to_str().unwrap()));
    std::fs::create_dir_all(&sibling).unwrap();
    let tp_sub = e.session_file(&sub, "sess-sub");
    write(&tp_sub, &live_lines("sess-sub", &sub, &[user("NESTED_MARK サブディレクトリでの決定")]));
    let tp_sib = e.session_file(&sibling, "sess-sib");
    write(&tp_sib, &live_lines("sess-sib", &sibling, &[user("NESTED_MARK 別プロジェクト SIBLING_MARK")]));
    let v = search_as(&e, &e.a, Some("sess-other"), "NESTED_MARK");
    assert!(hits(&v).iter().any(|h| h["session_id"] == "sess-sub"), "{v}");
    assert!(hits(&v).iter().all(|h| h["session_id"] != "sess-sib"), "{v}");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM sources WHERE session_id='sess-sib'"), 0);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM events WHERE text LIKE '%SIBLING_MARK%'"), 0);
}
