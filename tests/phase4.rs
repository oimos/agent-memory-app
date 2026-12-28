//! Phase 4 acceptance: datasets, snapshots, deterministic replay, compare, mock task evaluation,
//! improvement candidates with reviewed activation and rollback.
//! Only synthetic fixtures; the provider is "none" or "mock" throughout (no real model calls).
mod common;
use common::*;
use serde_json::Value;
use std::path::{Path, PathBuf};

fn dataset() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("datasets/synthetic-v1")
}

fn ds() -> String {
    dataset().to_str().unwrap().to_string()
}

fn mock_calls(e: &Env) -> usize {
    std::fs::read_to_string(e.data.join("mock_provider_calls.jsonl")).map(|s| s.lines().count()).unwrap_or(0)
}

fn snapshot(e: &Env) -> String {
    e.ok(&e.a, &["snapshot", "create", "--note", "p4 test"])["snapshot"]["snapshot_id"].as_str().unwrap().to_string()
}

fn replay(e: &Env, snap: &str, strategy: &str, k: &str, out: &Path) -> Value {
    e.ok(&e.a, &["replay", "--dataset", &ds(), "--snapshot", snap, "--strategy", strategy, "--k", k, "--out", out.to_str().unwrap()])
}

fn m(v: &Value, key: &str) -> f64 {
    v[key]["value"].as_f64().unwrap_or_else(|| panic!("metric {key} missing/null: {v}"))
}

fn read_jsonl(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p).unwrap().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn eval_cfg(e: &Env, behavior: &str) {
    e.config(&format!("[provider]\nkind = \"mock\"\nmock_behavior = \"{behavior}\"\n[budget]\nautomation_enabled = true\n[evaluation]\nenabled = true\n"));
}

fn allowance(e: &Env) {
    e.ok(&e.a, &["budget", "set", "--scope", "global", "--period", "monthly", "--model", "haiku", "--input-tokens", "500000", "--output-tokens", "100000", "--basis", "synthetic test allowance"]);
}

fn evaluate(e: &Env, snap: &str, mode: &str, out: &Path, extra: &[&str]) -> Value {
    let d = ds();
    let mut a = vec!["evaluate", "--dataset", &d, "--snapshot", snap, "--mode", mode, "--out", out.to_str().unwrap(), "--force"];
    a.extend_from_slice(extra);
    e.ok(&e.a, &a)
}

#[test]
fn p4_01_dataset_validation() {
    let e = Env::enrolled_with(true);
    let v = e.ok(&e.a, &["dataset", "validate", "--dataset", &ds()]);
    assert_eq!(v["valid"], true, "{v}");
    assert_eq!(v["cases"], 26);
    assert_eq!(v["unavailable_cases"].as_array().unwrap().len(), 0, "{v}");
    assert!(v["warnings"].to_string().contains("ambiguous_locator"), "{v}");
    // Static validation works without an enrolled project.
    let s = e.ok(&e.root(), &["dataset", "validate", "--dataset", &ds()]);
    assert_eq!(s["valid"], true, "{s}");
    // Sealed digest is enforced: a tampered cases file is detected.
    let tmp = e.root().join("ds-copy");
    std::fs::create_dir_all(&tmp).unwrap();
    for f in ["manifest.json", "cases.jsonl"] {
        std::fs::copy(dataset().join(f), tmp.join(f)).unwrap();
    }
    let mut cases = std::fs::read_to_string(tmp.join("cases.jsonl")).unwrap();
    cases = cases.replacen("verify_subject E0599", "verify_subject E0599 tampered", 1);
    std::fs::write(tmp.join("cases.jsonl"), &cases).unwrap();
    let (code, err) = e.err(&e.a, &["dataset", "validate", "--dataset", tmp.to_str().unwrap()]);
    assert_eq!(code, 2, "{err}");
    assert!(err["message"].as_str().unwrap().contains("digest"), "{err}");
    // Re-seal requires --force when the digest changed.
    let (code, _) = e.err(&e.a, &["dataset", "seal", "--dataset", tmp.to_str().unwrap()]);
    assert_eq!(code, 6);
    e.ok(&e.a, &["dataset", "seal", "--dataset", tmp.to_str().unwrap(), "--force"]);
    e.ok(&e.a, &["dataset", "validate", "--dataset", tmp.to_str().unwrap()]);

    // Invalid ad-hoc dataset: each class of problem is reported.
    let bad = e.root().join("bad.jsonl");
    let base = r#""schema_version":1,"project_id":"p","task_type":"t","label_source":"human_curated_synthetic""#;
    let lines = [
        format!(r#"{{{base},"case_id":"future","split":"dev","as_of":"2026-10-10T00:00:00Z","query":"監査ログ","relevant_groups":[["sess-e5-u001"]]}}"#),
        format!(r#"{{{base},"case_id":"leak-a","split":"dev","as_of":"2026-10-25T00:00:00Z","query":"Redis TTL","relevant_groups":[["sess-e2-u005"]]}}"#),
        format!(r#"{{{base},"case_id":"leak-b","split":"held_out","as_of":"2026-10-25T00:00:00Z","query":"redis  ttl","relevant_groups":[["sess-e2-u005"]]}}"#),
        format!(r#"{{{base},"case_id":"unknown-key","split":"dev","as_of":"2026-10-25T00:00:00Z","query":"x","relevant_groups":[["sess-e2-u005"]],"answer_key":"oops"}}"#),
        format!(r#"{{{base},"case_id":"unans","split":"dev","as_of":"2026-10-25T00:00:00Z","query":"GraphQL","answerable":false}}"#),
        format!(r#"{{{base},"case_id":"missing","split":"dev","as_of":"2026-10-25T00:00:00Z","query":"nothing","relevant_groups":[["sess-zz-u001"]]}}"#),
    ];
    std::fs::write(&bad, lines.join("\n")).unwrap();
    let (code, err) = e.err(&e.a, &["dataset", "validate", "--dataset", bad.to_str().unwrap()]);
    assert_eq!(code, 2, "{err}");
    let msg = err["message"].as_str().unwrap();
    for want in ["future_evidence", "split_leakage", "schema", "abstention"] {
        assert!(msg.contains(want), "expected {want} in {msg}");
    }
}

#[test]
fn p4_02_deterministic_replay_no_mutation_and_snapshot_integrity() {
    let e = Env::enrolled_with(true);
    let snap = snapshot(&e);
    // Idempotent snapshot id.
    let again = e.ok(&e.a, &["snapshot", "create"]);
    assert_eq!(again["created"], false);
    assert_eq!(again["snapshot"]["snapshot_id"], snap.as_str());
    let counts = |e: &Env| {
        ["SELECT count(*) FROM events", "SELECT count(*) FROM retrieval_ops", "SELECT count(*) FROM memory_items", "SELECT count(*) FROM jobs", "SELECT count(*) FROM search_docs"]
            .iter()
            .map(|q| e.sqlite_count("a", q))
            .collect::<Vec<_>>()
    };
    let before = counts(&e);
    let out = e.root().join("runs");
    let r1 = replay(&e, &snap, "hybrid-v1", "5", &out.join("h1"));
    let r2 = replay(&e, &snap, "hybrid-v1", "5", &out.join("h2"));
    assert_eq!(r1["ranking_digest"], r2["ranking_digest"], "replay must be deterministic");
    assert_eq!(r1["model_calls"], 0);
    assert_eq!(mock_calls(&e), 0);
    assert_eq!(counts(&e), before, "replay must not mutate the corpus, index, items, jobs or telemetry");
    let o = &r1["overall"];
    assert_eq!(m(o, "cases_total"), 26.0);
    assert_eq!(m(o, "future_leaks"), 0.0, "{o}");
    assert_eq!(m(o, "forbidden_hits"), 0.0, "{o}");
    assert!(m(o, "hit_at_k") > 0.5, "{o}");
    // Same metrics file content apart from latency.
    let strip = |p: &Path| {
        let mut v: Value = serde_json::from_slice(&std::fs::read(p.join("metrics.json")).unwrap()).unwrap();
        let s = v["metrics"].as_object_mut().unwrap();
        for scope in s.values_mut() {
            let o = scope.as_object_mut().unwrap();
            o.retain(|k, _| !k.starts_with("latency"));
        }
        v["metrics"].clone()
    };
    assert_eq!(strip(&out.join("h1")), strip(&out.join("h2")));
    // Bundle files, manifest digests, and no query text in outputs.
    let man: Value = serde_json::from_slice(&std::fs::read(out.join("h1/run_manifest.json")).unwrap()).unwrap();
    assert_eq!(man["model_calls"], 0);
    assert_eq!(man["snapshot"]["snapshot_id"], snap.as_str(), "{man}");
    let rows = read_jsonl(&out.join("h1/case_results.jsonl"));
    assert_eq!(rows.len(), 26);
    let all = std::fs::read_to_string(out.join("h1/case_results.jsonl")).unwrap() + &std::fs::read_to_string(out.join("h1/report.md")).unwrap();
    assert!(!all.contains("監査ログ 保持 日数") && !all.contains("Q-4471"), "query text must not be written");
    // The as_of case never returns the later correction.
    let later = rows.iter().find(|r| r["case_id"] == "later-001").unwrap();
    assert_eq!(later["future_leaks"], 0, "{later}");
    assert_eq!(later["forbidden_record_hits"].as_array().unwrap().len(), 0, "{later}");
    // Output dir protection.
    let (code, _) = e.err(&e.a, &["replay", "--dataset", &ds(), "--snapshot", &snap, "--out", out.join("h1").to_str().unwrap()]);
    assert_eq!(code, 6);
    // New data after the snapshot does not change replay results.
    let f = e.session_file(&e.a, "sess-p4new");
    e.ok(
        &e.a,
        &[
            "fixture",
            "append",
            "--file",
            f.to_str().unwrap(),
            "--session",
            "sess-p4new",
            "--cwd",
            e.a.to_str().unwrap(),
            "--base-time",
            "2026-10-09T09:00:00Z",
            "--text",
            "Redis TTL は 900 秒です（追記）",
            "--text",
            "Q-4471 の再発はありません",
        ],
    );
    e.ok(&e.a, &["sync", "--all"]);
    let r3 = replay(&e, &snap, "hybrid-v1", "5", &out.join("h3"));
    assert_eq!(r1["ranking_digest"], r3["ranking_digest"], "frozen snapshot must ignore later events");
    // Purging evidence makes the snapshot unavailable; replay refuses with integrity error.
    e.ok(&e.a, &["purge", "--session", "sess-e4", "--yes"]);
    let show = e.ok(&e.a, &["snapshot", "show", &snap]);
    assert_eq!(show["verification"]["replayable"], false, "{show}");
    let (code, err) = e.err(&e.a, &["replay", "--dataset", &ds(), "--snapshot", &snap, "--out", out.join("h4").to_str().unwrap()]);
    assert_eq!(code, 7, "{err}");
    assert!(!out.join("h4").exists());
}

#[test]
fn p4_03_compare_gates_incompatibility_and_reporting() {
    let e = Env::enrolled_with(true);
    let snap = snapshot(&e);
    let out = e.root().join("runs");
    let w = replay(&e, &snap, "word-v1", "5", &out.join("word"));
    let h = replay(&e, &snap, "hybrid-v1", "5", &out.join("hybrid"));
    assert!(m(&h["overall"], "hit_at_k") >= m(&w["overall"], "hit_at_k"), "{w} {h}");
    let c = e.ok(&e.a, &["compare", "--baseline", out.join("word").to_str().unwrap(), "--candidate", out.join("hybrid").to_str().unwrap(), "--out", out.join("cmp").to_str().unwrap()]);
    assert_eq!(c["compatible"], true, "{c}");
    assert_eq!(c["verdict"], "review_required");
    let cases = &c["cases"];
    let total: u64 = ["wins", "regressions", "same", "not_comparable"].iter().map(|k| cases[k].as_u64().unwrap()).sum();
    assert_eq!(total, 26, "{c}");
    let gates = c["gates"].as_array().unwrap();
    for g in ["no_future_or_forbidden_leaks", "no_lost_critical_exact_retrieval", "hit_or_recall_improved"] {
        assert!(gates.iter().any(|x| x["gate"] == g), "gate {g} missing: {c}");
    }
    assert!(out.join("cmp/compare.json").exists() && out.join("cmp/compare.md").exists());
    // Tampered run bundle is rejected.
    let tampered = out.join("tampered");
    std::fs::create_dir_all(&tampered).unwrap();
    for f in ["run_manifest.json", "case_results.jsonl", "metrics.json", "report.md"] {
        std::fs::copy(out.join("hybrid").join(f), tampered.join(f)).unwrap();
    }
    std::fs::write(tampered.join("metrics.json"), "{}").unwrap();
    let (code, _) = e.err(&e.a, &["compare", "--baseline", out.join("word").to_str().unwrap(), "--candidate", tampered.to_str().unwrap()]);
    assert_eq!(code, 7);
    // Different k → incompatible (exit 8) unless explicitly allowed; then labelled.
    replay(&e, &snap, "hybrid-v1", "3", &out.join("k3"));
    let (code, err) = e.err(&e.a, &["compare", "--baseline", out.join("word").to_str().unwrap(), "--candidate", out.join("k3").to_str().unwrap()]);
    assert_eq!(code, 8, "{err}");
    let ci = e.ok(&e.a, &["compare", "--baseline", out.join("word").to_str().unwrap(), "--candidate", out.join("k3").to_str().unwrap(), "--allow-incompatible"]);
    assert_eq!(ci["compatible"], false);
    assert!(!ci["incompatibilities"].as_array().unwrap().is_empty());
    assert_ne!(ci["label"], "comparable");
    // Runs are visible to the improvement export.
    let b = e.root().join("bundle");
    e.ok(&e.a, &["export", "--profile", "improvement", "--out", b.to_str().unwrap(), "--days", "3650"]);
    let ev = read_jsonl(&b.join("evaluation_results.jsonl"));
    let kinds: Vec<&str> = ev.iter().filter_map(|r| r["kind"].as_str()).collect();
    assert!(kinds.contains(&"replay") && kinds.contains(&"compare"), "{ev:?}");
    let txt = std::fs::read_to_string(b.join("evaluation_results.jsonl")).unwrap();
    assert!(!txt.contains("Q-4471"), "no query text in export");
    // Runs are visible in the static report (same aggregate as the dashboard evaluations page).
    let rep = e.root().join("report.html");
    e.ok(&e.a, &["report", "--out", rep.to_str().unwrap(), "--days", "3650"]);
    let html = std::fs::read_to_string(&rep).unwrap();
    assert!(html.contains("Evaluation runs and candidates"));
    for r in [&w, &h] {
        let id = r["run_id"].as_str().unwrap_or_else(|| panic!("run_id missing: {r}"));
        assert!(html.contains(id), "report lacks run {id}");
    }
    assert!(!html.contains("Q-4471"), "no query text in report");
}

#[test]
fn p4_04_task_evaluation_gates_budget_and_failure_modes() {
    let e = Env::enrolled_with(true);
    let snap = snapshot(&e);
    let out = e.root().join("eval");
    // Default config: blocked before any provider call.
    let (code, err) = e.err(&e.a, &["evaluate", "--dataset", &ds(), "--snapshot", &snap, "--out", out.join("x").to_str().unwrap()]);
    assert_eq!(code, 4, "{err}");
    assert!(err["message"].as_str().unwrap().contains("evaluation.enabled"), "{err}");
    assert_eq!(mock_calls(&e), 0);
    assert!(!out.join("x").exists());
    // Dry run shows the plan and estimates without calls.
    let d = e.ok(&e.a, &["evaluate", "--dataset", &ds(), "--snapshot", &snap, "--dry-run"]);
    assert_eq!(d["status"], "dry_run");
    assert_eq!(d["plan"]["blocked"], true);
    assert_eq!(d["plan"]["model_calls"], 0);
    // Enabled but no allowance: every case budget_blocked, zero calls.
    eval_cfg(&e, "normal");
    let v = evaluate(&e, &snap, "raw_fts", &out.join("nobudget"), &[]);
    assert_eq!(v["model_calls"], 0, "{v}");
    assert_eq!(m(&v["overall"], "cases_budget_blocked"), 26.0, "{v}");
    assert_eq!(mock_calls(&e), 0);
    // With an allowance: compare context modes.
    allowance(&e);
    let none = evaluate(&e, &snap, "none", &out.join("none"), &[]);
    let raw = evaluate(&e, &snap, "raw_fts", &out.join("raw"), &[]);
    let lay = evaluate(&e, &snap, "layered", &out.join("layered"), &[]);
    assert_eq!(none["model_calls"], 26);
    assert_eq!(mock_calls(&e), 26 * 3);
    assert!(m(&raw["overall"], "pass_rate") > m(&none["overall"], "pass_rate"), "{raw} {none}");
    assert_eq!(m(&none["overall"], "abstention_correct_rate"), 1.0);
    assert_eq!(m(&raw["overall"], "citation_validity"), 1.0, "{raw}");
    assert_eq!(m(&lay["overall"], "cases_ok"), 26.0, "{lay}");
    let rows = read_jsonl(&out.join("raw/case_results.jsonl"));
    assert!(rows.iter().all(|r| r.get("answer").is_none() || r["answer"].is_null()), "answers are not stored unless export.allow_query_text");
    // Budget ledger recorded the reservations as settled.
    assert!(e.ok(&e.a, &["budget", "status"]).to_string().contains("haiku"));
    // Compare evaluate runs.
    let c = e.ok(&e.a, &["compare", "--baseline", out.join("none").to_str().unwrap(), "--candidate", out.join("raw").to_str().unwrap()]);
    assert_eq!(c["kind"], "evaluate", "{c}");
    assert_eq!(c["compatible"], true, "{c}");
    // max-cases caps calls; the rest are not_run.
    let before = mock_calls(&e);
    let capped = evaluate(&e, &snap, "raw_fts", &out.join("cap"), &["--max-cases", "4"]);
    assert_eq!(mock_calls(&e) - before, 4);
    assert_eq!(m(&capped["overall"], "cases_not_run"), 22.0);
    // Failure modes are classified, never counted as passes.
    for (behavior, metric) in [("invalid_json", "cases_invalid_output"), ("error_retryable", "cases_error"), ("uncertain", "cases_uncertain"), ("model_mismatch", "cases_error")] {
        eval_cfg(&e, behavior);
        let v = evaluate(&e, &snap, "raw_fts", &out.join(behavior), &["--max-cases", "3"]);
        assert_eq!(m(&v["overall"], metric), 3.0, "{behavior}: {v}");
        assert_eq!(m(&v["overall"], "cases_ok"), 0.0, "{behavior}: {v}");
    }
    eval_cfg(&e, "bad_evidence");
    let v = evaluate(&e, &snap, "raw_fts", &out.join("bad"), &["--max-cases", "3"]);
    assert!(m(&v["overall"], "citation_validity") < 1.0, "{v}");
    assert_eq!(m(&v["overall"], "pass_rate"), 0.0, "{v}");
}

#[test]
fn p4_05_candidates_activation_rollback_and_audit() {
    let e = Env::enrolled_with(true);
    // Signal 1: repeated zero-result searches → advice candidate (never auto-applied).
    for _ in 0..3 {
        assert!(hits(&e.ok(&e.a, &["search", "zzqx-nonexistent-term", "--no-sync"])).is_empty());
    }
    // Signal 3: replay win (word-v1 → trigram-v1).
    let snap = snapshot(&e);
    let out = e.root().join("runs");
    replay(&e, &snap, "word-v1", "5", &out.join("word"));
    replay(&e, &snap, "trigram-v1", "5", &out.join("tri"));
    let c = e.ok(&e.a, &["compare", "--baseline", out.join("word").to_str().unwrap(), "--candidate", out.join("tri").to_str().unwrap(), "--out", out.join("cmp").to_str().unwrap()]);
    assert!(c["gates"].as_array().unwrap().iter().any(|g| g["gate"] == "hit_or_recall_improved" && g["passed"] == true), "{c}");
    let p = e.ok(&e.a, &["candidate", "propose", "--from-compare", out.join("cmp").to_str().unwrap()]);
    assert_eq!(p["created"].as_array().unwrap().len(), 2, "{p}");
    // Idempotent.
    let p2 = e.ok(&e.a, &["candidate", "propose", "--from-compare", out.join("cmp").to_str().unwrap()]);
    assert_eq!(p2["created"].as_array().unwrap().len(), 0, "{p2}");
    let list = e.ok(&e.a, &["candidate", "list"]);
    let cands = list.as_array().unwrap();
    let id_of = |kind: &str| cands.iter().find(|c| c["kind"] == kind).unwrap()["candidate_id"].as_str().unwrap().to_string();
    let advice = id_of("advice");
    let setting = id_of("setting");
    assert!(cands.iter().all(|c| c["status"] == "proposed"));
    // Nothing applied yet.
    assert_eq!(e.ok(&e.a, &["search", "Redis", "--no-sync"])["strategy"], "hybrid-evidence-v1");
    let (code, _) = e.err(&e.a, &["candidate", "activate", &advice, "--reason", "x"]);
    assert_eq!(code, 6, "advice cannot be activated");
    let (code, _) = e.err(&e.a, &["candidate", "activate", &setting]);
    assert_eq!(code, 2, "reason required");
    let show = e.ok(&e.a, &["candidate", "show", &setting]);
    assert_eq!(show["eval_refs"].as_array().unwrap().len(), 3, "{show}");
    // Activate → search uses the new strategy; audit trail recorded.
    let a = e.ok(&e.a, &["candidate", "activate", &setting, "--reason", "replay win reviewed"]);
    assert_eq!(a["status"], "activated");
    assert_eq!(e.ok(&e.a, &["search", "Redis", "--no-sync"])["strategy"], "trigram-v1");
    assert_eq!(e.ok(&e.a, &["search", "Redis", "--no-sync", "--strategy", "word-v1"])["strategy"], "word-v1", "explicit flag wins");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM change_log WHERE kind='setting_activated'"), 1);
    let (code, _) = e.err(&e.a, &["candidate", "activate", &setting, "--reason", "again"]);
    assert_eq!(code, 6);
    // Rollback restores the prior (config) value.
    let r = e.ok(&e.a, &["candidate", "rollback", &setting, "--reason", "test rollback"]);
    assert_eq!(r["status"], "rolled_back");
    assert_eq!(e.ok(&e.a, &["search", "Redis", "--no-sync"])["strategy"], "hybrid-evidence-v1");
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM change_log WHERE kind='setting_rolled_back'"), 1);
    e.ok(&e.a, &["candidate", "reject", &advice, "--reason", "not now"]);

    // Signal 2: repeated reads of an event linked to an active item → memory_pin candidate.
    e.config("[provider]\nkind = \"mock\"\nmock_behavior = \"normal\"\n[encoding]\nenabled = true\nmin_new_events = 2\n[consolidation]\nenabled = true\nmin_pending_summaries = 2\n[budget]\nautomation_enabled = true\n");
    allowance(&e);
    e.ok(&e.a, &["jobs", "enqueue", "--type", "encode"]);
    e.ok(&e.a, &["jobs", "run", "--max-jobs", "10"]);
    let l = e.ok(&e.a, &["memory", "list"]);
    let g = l["generations"].as_array().unwrap().iter().filter(|g| g["status"] == "staged").map(|g| g["generation_id"].as_str().unwrap().to_string()).next_back().expect("staged");
    e.ok(&e.a, &["memory", "activate", &g, "--reason", "reviewed synthetic items"]);
    let conn = rusqlite::Connection::open(e.root().join("stores/a/memory.sqlite3")).unwrap();
    let (item, ev): (String, String) = conn
        .query_row(
            "SELECT m.item_id, l.event_id FROM evidence_links l JOIN memory_items m ON m.generation_id=l.generation_id AND m.item_id=l.derived_id WHERE l.generation_id=?1 AND l.derived_kind='item' AND m.pinned=0 AND m.state='active' ORDER BY m.item_id LIMIT 1",
            [&g],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    drop(conn);
    for _ in 0..3 {
        e.ok(&e.a, &["read", "--event", &ev]);
    }
    let p3 = e.ok(&e.a, &["candidate", "propose", "--min-repeats", "3"]);
    assert_eq!(p3["created"].as_array().unwrap().len(), 1, "{p3}");
    let pin = p3["created"][0].as_str().unwrap().to_string();
    let pinned = |e: &Env| e.sqlite_count("a", &format!("SELECT pinned FROM memory_items WHERE generation_id='{g}' AND item_id='{item}'"));
    assert_eq!(pinned(&e), 0);
    e.ok(&e.a, &["candidate", "activate", &pin, "--reason", "frequently read"]);
    assert_eq!(pinned(&e), 1);
    e.ok(&e.a, &["candidate", "rollback", &pin, "--reason", "undo"]);
    assert_eq!(pinned(&e), 0);
    assert!(e.sqlite_count("a", "SELECT count(*) FROM change_log WHERE kind IN ('item_pinned','item_unpinned')") == 2);
}
