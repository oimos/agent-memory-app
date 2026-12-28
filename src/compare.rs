//! Phase 4: baseline vs candidate run comparison. Checks compatibility, reports metric
//! deltas, per-case wins/regressions and review gates. The verdict is always
//! `review_required`: no threshold ever activates anything automatically.

use crate::app::Ctx;
use crate::error::Code;
use crate::replay::{self, round6};
use crate::util;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub struct Run {
    pub manifest: Value,
    pub metrics: Value,
    pub cases: BTreeMap<String, Value>,
}

pub fn load_run(dir: &Path) -> Result<Run> {
    let read = |n: &str| -> Result<String> { std::fs::read_to_string(dir.join(n)).map_err(|e| crate::error::app_err(Code::NotFound, format!("{}: {e}", dir.join(n).display()))) };
    let manifest: Value = serde_json::from_str(&read("run_manifest.json")?)?;
    if manifest["schema_version"] != replay::RUN_SCHEMA_VERSION {
        crate::bail_code!(Code::Incompatible, "{}: unsupported run schema_version", dir.display());
    }
    // Verify file digests recorded in the manifest (tamper/partial-copy check).
    if let Some(files) = manifest["files"].as_object() {
        for (name, meta) in files {
            let b = std::fs::read(dir.join(name)).map_err(|e| crate::error::app_err(Code::Integrity, format!("{name}: {e}")))?;
            if meta["blake3"].as_str() != Some(util::hash_hex(&b).as_str()) {
                crate::bail_code!(Code::Integrity, "{}: {name} does not match run_manifest digest", dir.display());
            }
        }
    }
    let metrics: Value = serde_json::from_str(&read("metrics.json")?)?;
    let mut cases = BTreeMap::new();
    for l in read("case_results.jsonl")?.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(l)?;
        cases.insert(v["case_id"].as_str().unwrap_or("").to_string(), v);
    }
    Ok(Run { manifest, metrics: metrics["metrics"].clone(), cases })
}

pub fn incompatibilities(b: &Value, c: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut chk = |name: &str, x: &Value, y: &Value| {
        if x != y {
            out.push(format!("{name}: baseline={x} candidate={y}"));
        }
    };
    chk("kind", &b["kind"], &c["kind"]);
    chk("dataset.digest", &b["dataset"]["digest"], &c["dataset"]["digest"]);
    chk("snapshot.corpus_digest", &b["snapshot"]["corpus_digest"], &c["snapshot"]["corpus_digest"]);
    chk("snapshot.cutoff_rowid", &b["snapshot"]["cutoff_rowid"], &c["snapshot"]["cutoff_rowid"]);
    chk("k", &b["k"], &c["k"]);
    if b["kind"] == "evaluate" {
        chk("model.requested", &b["model"]["requested"], &c["model"]["requested"]);
        chk("provider", &b["model"]["provider"], &c["model"]["provider"]);
        chk("retrieval_token_budget", &b["budget"]["retrieval_token_budget"], &c["budget"]["retrieval_token_budget"]);
        chk("max_output_tokens", &b["budget"]["max_output_tokens"], &c["budget"]["max_output_tokens"]);
        chk("prompt_version", &b["prompt_version"], &c["prompt_version"]);
    }
    out
}

/// Per-case comparable score: (primary, secondary). Higher is better.
fn case_score(kind: &str, c: &Value) -> Option<(f64, f64)> {
    if c["status"] != "ok" {
        return None;
    }
    let f = |k: &str| c.get(k).and_then(|v| v.as_f64().or_else(|| v.as_bool().map(|b| if b { 1.0 } else { 0.0 })));
    if kind == "evaluate" {
        return Some((f("pass").unwrap_or(0.0), f("evidence_coverage").unwrap_or(0.0)));
    }
    if c["answerable"] == true { Some((f("recall").unwrap_or(0.0), f("rr").unwrap_or(0.0))) } else { Some((1.0 - f("returned_any").unwrap_or(0.0), 0.0)) }
}

fn val(m: &Value, k: &str) -> Option<f64> {
    m["overall"][k]["value"].as_f64()
}

pub fn compare(ctx: &Ctx, baseline: &Path, candidate: &Path, out: Option<&Path>, allow_incompatible: bool, force: bool) -> Result<Value> {
    let b = load_run(baseline)?;
    let c = load_run(candidate)?;
    let inc = incompatibilities(&b.manifest, &c.manifest);
    if !inc.is_empty() && !allow_incompatible {
        crate::bail_code!(Code::Incompatible, "runs are not comparable: {}", inc.join("; "));
    }
    let kind = b.manifest["kind"].as_str().unwrap_or("replay").to_string();
    let metric_names: Vec<&str> = if kind == "evaluate" {
        vec![
            "pass_rate",
            "answerable_pass_rate",
            "abstention_correct_rate",
            "citation_validity",
            "evidence_precision",
            "evidence_coverage",
            "mean_context_tokens",
            "usage_input_tokens",
            "usage_output_tokens",
            "cases_error",
            "cases_budget_blocked",
        ]
    } else {
        vec![
            "hit_at_k",
            "recall_at_k",
            "all_required_at_k",
            "precision_at_k",
            "mrr_at_k",
            "critical_hit_at_k",
            "unanswerable_returned_any_rate",
            "zero_result_rate",
            "mean_returned_bytes",
            "latency_p50_ms",
            "latency_p95_ms",
            "future_leaks",
            "forbidden_hits",
        ]
    };
    let mut deltas = Map::new();
    for m in &metric_names {
        let (x, y) = (val(&b.metrics, m), val(&c.metrics, m));
        deltas.insert(m.to_string(), json!({"baseline": x, "candidate": y, "delta": match (x, y) { (Some(x), Some(y)) => json!(round6(y - x)), _ => Value::Null }}));
    }
    let mut per_case = Vec::new();
    let (mut wins, mut regs, mut ties, mut skipped) = (0, 0, 0, 0);
    let mut lost_critical = Vec::new();
    for (id, bc) in &b.cases {
        let Some(cc) = c.cases.get(id) else {
            skipped += 1;
            per_case.push(json!({"case_id": id, "change": "missing_in_candidate"}));
            continue;
        };
        let (bs, cs) = (case_score(&kind, bc), case_score(&kind, cc));
        let change = match (bs, cs) {
            (Some(x), Some(y)) if y.0 > x.0 + 1e-9 || ((y.0 - x.0).abs() <= 1e-9 && y.1 > x.1 + 1e-9) => {
                wins += 1;
                "win"
            }
            (Some(x), Some(y)) if y.0 + 1e-9 < x.0 || ((y.0 - x.0).abs() <= 1e-9 && y.1 + 1e-9 < x.1) => {
                regs += 1;
                "regression"
            }
            (Some(_), Some(_)) => {
                ties += 1;
                "same"
            }
            _ => {
                skipped += 1;
                "not_comparable"
            }
        };
        let hitk = if kind == "evaluate" { "pass" } else { "hit" };
        if bc["critical"] == true && bc[hitk] == true && cc[hitk] != true {
            lost_critical.push(id.clone());
        }
        per_case.push(json!({"case_id": id, "split": bc["split"], "task_type": bc["task_type"], "baseline": bs.map(|s| json!([round6(s.0), round6(s.1)])), "candidate": cs.map(|s| json!([round6(s.0), round6(s.1)])), "change": change}));
    }
    let ev = &ctx.config.evaluation;
    let leaks = val(&c.metrics, "future_leaks").unwrap_or(0.0) + val(&c.metrics, "forbidden_hits").unwrap_or(0.0);
    let not_worse = |m: &str| match (val(&b.metrics, m), val(&c.metrics, m)) {
        (Some(x), Some(y)) => y + 1e-9 >= x,
        _ => true,
    };
    let improved = |m: &str| match (val(&b.metrics, m), val(&c.metrics, m)) {
        (Some(x), Some(y)) => y > x + 1e-9,
        _ => false,
    };
    let within = |m: &str, pct: f64, floor: f64| match (val(&b.metrics, m), val(&c.metrics, m)) {
        (Some(x), Some(y)) => y <= x * (1.0 + pct / 100.0) + floor,
        _ => true,
    };
    let gates = if kind == "evaluate" {
        vec![
            json!({"gate": "no_lost_critical_cases", "passed": lost_critical.is_empty(), "detail": lost_critical}),
            json!({"gate": "pass_rate_not_worse", "passed": not_worse("pass_rate")}),
            json!({"gate": "citation_validity_not_worse", "passed": not_worse("citation_validity")}),
            json!({"gate": "pass_rate_improved", "passed": improved("pass_rate"), "target": true}),
        ]
    } else {
        vec![
            json!({"gate": "no_future_or_forbidden_leaks", "passed": leaks == 0.0, "detail": leaks}),
            json!({"gate": "no_lost_critical_exact_retrieval", "passed": lost_critical.is_empty(), "detail": lost_critical}),
            json!({"gate": "hit_not_worse", "passed": not_worse("hit_at_k")}),
            json!({"gate": "recall_not_worse", "passed": not_worse("recall_at_k")}),
            json!({"gate": "hit_or_recall_improved", "passed": improved("hit_at_k") || improved("recall_at_k"), "target": true}),
            json!({"gate": "latency_regression_within", "passed": within("latency_p50_ms", ev.gate_max_latency_regression_pct, 1.0), "threshold_pct": ev.gate_max_latency_regression_pct}),
            json!({"gate": "result_size_regression_within", "passed": within("mean_returned_bytes", ev.gate_max_bytes_regression_pct, 0.0), "threshold_pct": ev.gate_max_bytes_regression_pct}),
        ]
    };
    let all_passed = gates.iter().all(|g| g["passed"] == true);
    let compare_id = util::new_id("cmp");
    let result = json!({
        "schema_version": 1,
        "compare_id": compare_id,
        "kind": kind,
        "compatible": inc.is_empty(),
        "incompatibilities": inc,
        "label": if inc.is_empty() { "comparable" } else { "INCOMPARABLE (forced with --allow-incompatible; deltas are not meaningful)" },
        "baseline": {"run_id": b.manifest["run_id"], "strategy": b.manifest["strategy"], "mode": b.manifest["mode"]},
        "candidate": {"run_id": c.manifest["run_id"], "strategy": c.manifest["strategy"], "mode": c.manifest["mode"]},
        "metric_deltas": deltas,
        "cases": {"wins": wins, "regressions": regs, "same": ties, "not_comparable": skipped},
        "per_case": per_case,
        "gates": gates,
        "gates_all_passed": all_passed,
        "verdict": "review_required",
        "note": "Gates are review aids for a small synthetic/curated sample; they never activate anything. Use `ccmem candidate propose --from-compare` and explicit `candidate activate` after review.",
    });
    if let Some(o) = out {
        let md = compare_md(&result);
        replay::publish_run(o, &[("compare.json", replay::pretty(&result)), ("compare.md", md.into_bytes())], force)?;
    }
    // Record the comparison when the runs belong to the selected project (metadata only).
    if let Ok(reg) = crate::registry::Registry::open(ctx, false)
        && let Ok(p) = crate::registry::select_project(ctx, &reg)
    {
        let manifest = json!({"baseline_run": b.manifest["run_id"], "candidate_run": c.manifest["run_id"], "compatible": result["compatible"], "gates": result["gates"], "cases": result["cases"]});
        let metrics = json!({"overall": result["metric_deltas"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), json!({"value": v["delta"], "denominator": null}))).collect::<Map<_, _>>())});
        let _ = replay::record_run(
            &p,
            &compare_id,
            "compare",
            None,
            None,
            c.manifest["strategy"].as_str(),
            c.manifest["mode"].as_str(),
            c.manifest["k"].as_u64().map(|k| k as usize),
            &metrics,
            &manifest,
            &[],
            if inc.is_empty() { "completed" } else { "incomparable" },
        );
    }
    Ok(result)
}

fn compare_md(r: &Value) -> String {
    let mut s = format!(
        "# CCMEM compare {}\n\n- baseline: `{}` ({})\n- candidate: `{}` ({})\n- compatibility: {}\n- verdict: **review_required**\n\n## Metric deltas\n\n| metric | baseline | candidate | delta |\n|---|---|---|---|\n",
        r["compare_id"].as_str().unwrap_or(""),
        r["baseline"]["run_id"].as_str().unwrap_or(""),
        r["baseline"]["strategy"].as_str().or(r["baseline"]["mode"].as_str()).unwrap_or(""),
        r["candidate"]["run_id"].as_str().unwrap_or(""),
        r["candidate"]["strategy"].as_str().or(r["candidate"]["mode"].as_str()).unwrap_or(""),
        r["label"].as_str().unwrap_or("")
    );
    if let Some(o) = r["metric_deltas"].as_object() {
        for (k, v) in o {
            s.push_str(&format!("| {k} | {} | {} | {} |\n", v["baseline"], v["candidate"], v["delta"]));
        }
    }
    s.push_str(&format!(
        "\n## Cases\n\nwins={} regressions={} same={} not_comparable={}\n\n| case | change |\n|---|---|\n",
        r["cases"]["wins"], r["cases"]["regressions"], r["cases"]["same"], r["cases"]["not_comparable"]
    ));
    for c in r["per_case"].as_array().into_iter().flatten().filter(|c| c["change"] != "same") {
        s.push_str(&format!("| {} | {} |\n", c["case_id"].as_str().unwrap_or(""), c["change"].as_str().unwrap_or("")));
    }
    s.push_str("\n## Gates (review aids)\n\n");
    for g in r["gates"].as_array().into_iter().flatten() {
        s.push_str(&format!("- {}: {}\n", g["gate"].as_str().unwrap_or(""), if g["passed"] == true { "pass" } else { "FAIL" }));
    }
    s.push_str("\nSmall synthetic samples are descriptive; review trade-offs before any activation.\n");
    s
}
