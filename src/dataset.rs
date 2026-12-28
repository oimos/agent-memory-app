//! Phase 4 evaluation datasets: versioned JSONL cases + immutable manifest with a digest.
//! Labels reference events by `evt-…` ID or by transcript `record_uuid` (stable across
//! machines, unlike event IDs, which depend on the source path). Validation resolves every
//! label against the frozen corpus (snapshot cutoff) and the case's `as_of` time.

use crate::error::Code;
use crate::util;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const DATASET_SCHEMA_VERSION: u32 = 1;
const SPLITS: &[&str] = &["train", "dev", "held_out"];
const LABEL_SOURCES: &[&str] = &["human_curated_synthetic", "human_curated", "imported_reviewed"];

fn yes() -> bool {
    true
}
fn one() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub schema_version: u32,
    pub case_id: String,
    pub split: String,
    pub project_id: String,
    pub as_of: String,
    pub query: String,
    pub task_type: String,
    #[serde(default = "yes")]
    pub answerable: bool,
    #[serde(default)]
    pub expected_abstention: Option<bool>,
    /// Groups are jointly required; locators inside a group are acceptable alternatives.
    #[serde(default)]
    pub relevant_groups: Vec<Vec<String>>,
    /// Shorthand: each locator is its own required group.
    #[serde(default)]
    pub relevant_event_ids: Vec<String>,
    /// Exact substrings a correct task answer must contain (deterministic grading).
    #[serde(default)]
    pub expected_identifiers: Vec<String>,
    /// Free-text facts for human rubric review (not auto-graded).
    #[serde(default)]
    pub required_facts: Vec<String>,
    /// Case-insensitive substrings a task answer must not assert.
    #[serde(default)]
    pub forbidden_facts: Vec<String>,
    /// Locators that must not be returned (e.g. a later correction outside the cutoff).
    #[serde(default)]
    pub forbidden_records: Vec<String>,
    /// Substrings whose presence in returned text indicates a leak (e.g. decoy project marker).
    #[serde(default)]
    pub forbidden_substrings: Vec<String>,
    #[serde(default)]
    pub critical: bool,
    #[serde(default = "one")]
    pub weight: f64,
    pub label_source: String,
    #[serde(default)]
    pub expected_answer: Option<String>,
    #[serde(default)]
    pub variant_group: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

impl Case {
    pub fn groups(&self) -> Vec<Vec<String>> {
        let mut g = self.relevant_groups.clone();
        g.extend(self.relevant_event_ids.iter().map(|e| vec![e.clone()]));
        g
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub dataset_id: String,
    pub version: String,
    pub project_id: String,
    pub created_at: String,
    pub cases_file: String,
    #[serde(default)]
    pub cases_digest: Option<String>,
    #[serde(default)]
    pub case_count: Option<usize>,
    pub label_source: String,
    #[serde(default)]
    pub sensitivity: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub limitations: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    pub case_id: Option<String>,
    pub line: Option<usize>,
    pub code: String,
    pub message: String,
}

fn issue(case: Option<&str>, line: Option<usize>, code: &str, msg: impl Into<String>) -> Issue {
    Issue { case_id: case.map(String::from), line, code: code.into(), message: msg.into() }
}

pub struct Dataset {
    #[allow(dead_code)] // kept for diagnostics/debug output
    pub path: PathBuf,
    pub manifest: Option<Manifest>,
    pub dataset_id: String,
    /// blake3 of the cases file bytes.
    pub digest: String,
    pub cases: Vec<Case>,
    pub problems: Vec<Issue>,
    pub warnings: Vec<Issue>,
    pub digest_mismatch: bool,
}

fn cases_path(path: &Path) -> Result<(PathBuf, Option<Manifest>)> {
    if path.is_dir() {
        let mp = path.join("manifest.json");
        let text = std::fs::read_to_string(&mp).map_err(|e| crate::error::app_err(Code::NotFound, format!("{}: {e}", mp.display())))?;
        let m: Manifest = serde_json::from_str(&text).map_err(|e| crate::error::app_err(Code::Usage, format!("invalid manifest.json: {e}")))?;
        if m.cases_file.contains('/') || m.cases_file.contains("..") || m.cases_file.is_empty() {
            crate::bail_code!(Code::Usage, "manifest.cases_file must be a plain file name inside the dataset directory");
        }
        Ok((path.join(&m.cases_file), Some(m)))
    } else if path.is_file() {
        Ok((path.to_path_buf(), None))
    } else {
        crate::bail_code!(Code::NotFound, "dataset not found: {}", path.display());
    }
}

fn valid_case_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

pub fn normalize_query(q: &str) -> String {
    q.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Load and statically validate a dataset (no corpus access).
pub fn load(path: &Path) -> Result<Dataset> {
    let (cp, manifest) = cases_path(path)?;
    let bytes = std::fs::read(&cp).map_err(|e| crate::error::app_err(Code::NotFound, format!("{}: {e}", cp.display())))?;
    if bytes.len() > 32 * 1024 * 1024 {
        crate::bail_code!(Code::Usage, "dataset file too large (> 32 MiB)");
    }
    let digest = util::hash_hex(&bytes);
    let text = String::from_utf8(bytes).map_err(|_| crate::error::app_err(Code::Usage, "dataset is not valid UTF-8"))?;
    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    let mut digest_mismatch = false;
    let dataset_id = match &manifest {
        Some(m) => {
            if m.schema_version != DATASET_SCHEMA_VERSION {
                problems.push(issue(None, None, "manifest_schema", format!("unsupported manifest schema_version {}", m.schema_version)));
            }
            match &m.cases_digest {
                Some(d) if *d != digest => {
                    digest_mismatch = true;
                    problems.push(issue(None, None, "digest_mismatch", "cases file does not match the sealed manifest digest (datasets are immutable; create a new version)"));
                }
                None => warnings.push(issue(None, None, "unsealed", "manifest has no cases_digest; run `ccmem dataset seal`")),
                _ => {}
            }
            if !LABEL_SOURCES.contains(&m.label_source.as_str()) {
                problems.push(issue(None, None, "label_source", format!("unknown manifest label_source '{}'", m.label_source)));
            }
            format!("{}@{}", m.dataset_id, m.version)
        }
        None => {
            warnings.push(issue(None, None, "no_manifest", "plain JSONL without manifest: not versioned/immutable; use a dataset directory for tracked experiments"));
            format!("adhoc-{}", &digest[..12])
        }
    };
    let mut cases = Vec::new();
    let mut ids = BTreeSet::new();
    for (i, line) in text.lines().enumerate() {
        let ln = i + 1;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                problems.push(issue(None, Some(ln), "json", format!("invalid JSON: {e}")));
                continue;
            }
        };
        let cid = v.get("case_id").and_then(|c| c.as_str()).map(String::from);
        let c: Case = match serde_json::from_value(v) {
            Ok(c) => c,
            Err(e) => {
                problems.push(issue(cid.as_deref(), Some(ln), "schema", e.to_string()));
                continue;
            }
        };
        let id = c.case_id.as_str();
        let mut p = |code: &str, m: String| problems.push(issue(Some(id), Some(ln), code, m));
        if c.schema_version != DATASET_SCHEMA_VERSION {
            p("schema_version", format!("unsupported schema_version {}", c.schema_version));
        }
        if !valid_case_id(id) {
            p("case_id", "case_id must match [A-Za-z0-9_.-]{1,64}".into());
        }
        if !ids.insert(c.case_id.clone()) {
            p("duplicate_id", "duplicate case_id".into());
        }
        if !SPLITS.contains(&c.split.as_str()) {
            p("split", format!("split must be one of {SPLITS:?}"));
        }
        if let Some(m) = &manifest
            && c.project_id != m.project_id
        {
            p("project_scope", format!("case project_id '{}' differs from manifest '{}'", c.project_id, m.project_id));
        }
        if util::parse_time(&c.as_of).is_err() {
            p("as_of", "as_of must be an RFC 3339 timestamp".into());
        }
        let qn = c.query.chars().count();
        if qn == 0 || qn > 1000 || c.query.trim().is_empty() {
            p("query", "query must be 1..1000 characters".into());
        }
        if c.task_type.trim().is_empty() || c.task_type.len() > 64 {
            p("task_type", "task_type required (<= 64 chars)".into());
        }
        if !(c.weight > 0.0 && c.weight <= 10.0) {
            p("weight", "weight must be in (0, 10]".into());
        }
        if !LABEL_SOURCES.contains(&c.label_source.as_str()) {
            p("label_source", format!("label_source must be one of {LABEL_SOURCES:?}"));
        }
        let groups = c.groups();
        if groups.iter().any(|g| g.is_empty()) {
            p("labels", "relevant_groups must not contain empty groups".into());
        }
        if c.answerable {
            if groups.is_empty() {
                p("labels", "answerable case needs relevant_groups or relevant_event_ids".into());
            }
            if c.expected_abstention == Some(true) {
                p("abstention", "answerable case cannot expect abstention".into());
            }
        } else {
            if !groups.is_empty() {
                p("labels", "unanswerable case must not list relevant evidence".into());
            }
            if c.expected_abstention != Some(true) {
                p("abstention", "unanswerable case requires expected_abstention: true".into());
            }
        }
        cases.push(c);
    }
    if cases.is_empty() && problems.is_empty() {
        problems.push(issue(None, None, "empty", "dataset has no cases"));
    }
    if let Some(m) = &manifest
        && let Some(n) = m.case_count
        && n != cases.len()
    {
        problems.push(issue(None, None, "case_count", format!("manifest case_count {n} != {} cases", cases.len())));
    }
    // Leakage between splits: identical normalized queries or shared variant groups.
    let mut by_q: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut by_v: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in &cases {
        by_q.entry(normalize_query(&c.query)).or_default().insert(c.split.clone());
        if let Some(v) = &c.variant_group {
            by_v.entry(v.clone()).or_default().insert(c.split.clone());
        }
    }
    for c in &cases {
        if by_q[&normalize_query(&c.query)].len() > 1 {
            problems.push(issue(Some(&c.case_id), None, "split_leakage", "the same query appears in more than one split"));
        }
        if let Some(v) = &c.variant_group
            && by_v[v].len() > 1
        {
            problems.push(issue(Some(&c.case_id), None, "split_leakage", format!("variant_group '{v}' spans more than one split")));
        }
    }
    cases.sort_by(|a, b| a.case_id.cmp(&b.case_id));
    Ok(Dataset { path: path.to_path_buf(), manifest, dataset_id, digest, cases, problems, warnings, digest_mismatch })
}

#[derive(Debug, Clone, Serialize)]
pub struct Resolved {
    pub id: i64,
    pub event_id: String,
    pub ts: Option<String>,
}

/// Resolve a locator (`evt-…` or record_uuid) against the frozen corpus.
pub fn resolve_locator(conn: &Connection, loc: &str, cutoff: i64) -> Result<Vec<Resolved>> {
    let sql = if loc.starts_with("evt-") {
        "SELECT id, event_id, ts FROM events WHERE event_id=?1 AND id<=?2 AND internal=0 ORDER BY id"
    } else {
        "SELECT id, event_id, ts FROM events WHERE record_uuid=?1 AND id<=?2 AND internal=0 ORDER BY id"
    };
    let mut st = conn.prepare_cached(sql)?;
    let v = st.query_map(params![loc, cutoff], |r| Ok(Resolved { id: r.get(0)?, event_id: r.get(1)?, ts: r.get(2)? }))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseLabels {
    /// Each group: the set of acceptable event IDs (alternatives).
    pub groups: Vec<BTreeSet<String>>,
    pub forbidden: BTreeSet<String>,
    /// Some labeled evidence is not in the frozen corpus (purged / never captured).
    pub unavailable: bool,
    pub problems: Vec<Issue>,
    pub warnings: Vec<Issue>,
}

/// Corpus-aware validation of one case: availability, ambiguity, future evidence.
pub fn resolve_case(conn: &Connection, c: &Case, cutoff: i64) -> Result<CaseLabels> {
    let as_of = util::parse_time(&c.as_of).ok().map(util::ts);
    let mut out = CaseLabels { groups: Vec::new(), forbidden: BTreeSet::new(), unavailable: false, problems: Vec::new(), warnings: Vec::new() };
    let id = Some(c.case_id.as_str());
    for g in c.groups() {
        let mut set = BTreeSet::new();
        let mut any_missing = false;
        for loc in &g {
            let r = resolve_locator(conn, loc, cutoff)?;
            if r.is_empty() {
                any_missing = true;
                continue;
            }
            if r.len() > 1 {
                out.warnings.push(issue(id, None, "ambiguous_locator", format!("'{loc}' matches {} events; treated as alternatives", r.len())));
            }
            for e in r {
                match (&e.ts, &as_of) {
                    (None, _) => out.problems.push(issue(id, None, "missing_ts", format!("'{loc}' has no timestamp; cannot prove it precedes as_of"))),
                    (Some(t), Some(a)) if t >= a => out.problems.push(issue(id, None, "future_evidence", format!("'{loc}' is at/after as_of ({t} >= {a})"))),
                    _ => {
                        set.insert(e.event_id);
                    }
                }
            }
        }
        if set.is_empty() {
            out.unavailable = true;
            out.warnings.push(issue(id, None, "unavailable", format!("no labeled evidence of group {g:?} is in the frozen corpus (purged or not captured); case excluded from denominators")));
        } else if any_missing {
            out.warnings.push(issue(id, None, "partially_unavailable", format!("some alternatives of {g:?} are not in the corpus")));
        }
        out.groups.push(set);
    }
    for loc in &c.forbidden_records {
        for e in resolve_locator(conn, loc, i64::MAX)? {
            out.forbidden.insert(e.event_id);
        }
    }
    Ok(out)
}

/// Full validation result as JSON (static + optional corpus checks).
pub fn validate(conn: Option<(&Connection, i64, &str)>, ds: &Dataset) -> Result<Value> {
    let mut problems = ds.problems.clone();
    let mut warnings = ds.warnings.clone();
    let mut unavailable = Vec::new();
    if let Some((conn, cutoff, _)) = conn {
        for c in &ds.cases {
            let r = resolve_case(conn, c, cutoff)?;
            if r.unavailable {
                unavailable.push(c.case_id.clone());
            }
            problems.extend(r.problems);
            warnings.extend(r.warnings);
        }
    }
    let mut by_split: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_type: BTreeMap<&str, usize> = BTreeMap::new();
    for c in &ds.cases {
        *by_split.entry(c.split.as_str()).or_default() += 1;
        *by_type.entry(c.task_type.as_str()).or_default() += 1;
    }
    Ok(json!({
        "dataset_id": ds.dataset_id,
        "digest": ds.digest,
        "manifest": ds.manifest.is_some(),
        "valid": problems.is_empty(),
        "cases": ds.cases.len(),
        "answerable": ds.cases.iter().filter(|c| c.answerable).count(),
        "unanswerable": ds.cases.iter().filter(|c| !c.answerable).count(),
        "by_split": by_split,
        "by_task_type": by_type,
        "corpus": conn.map(|(_, cutoff, label)| json!({"cutoff_rowid": cutoff, "source": label})),
        "unavailable_cases": unavailable,
        "problems": problems,
        "warnings": warnings,
    }))
}

/// Write cases_digest/case_count into the manifest. Refuses to change an existing seal.
pub fn seal(path: &Path, force: bool) -> Result<Value> {
    if !path.is_dir() {
        crate::bail_code!(Code::Usage, "seal requires a dataset directory containing manifest.json");
    }
    let ds = load(path)?;
    let static_problems: Vec<&Issue> = ds.problems.iter().filter(|p| p.code != "digest_mismatch" && p.code != "case_count").collect();
    if !static_problems.is_empty() {
        crate::bail_code!(Code::Usage, "dataset has {} validation problems; fix them before sealing (see `ccmem dataset validate`)", static_problems.len());
    }
    let mut m = ds.manifest.clone().expect("dir has manifest");
    if let Some(prev) = &m.cases_digest
        && *prev != ds.digest
        && !force
    {
        crate::bail_code!(Code::Conflict, "manifest is already sealed with a different digest; datasets are immutable — bump `version` and use --force only for a new version");
    }
    let prior = m.cases_digest.clone();
    m.cases_digest = Some(ds.digest.clone());
    m.case_count = Some(ds.cases.len());
    let mut text = serde_json::to_string_pretty(&m)?;
    text.push('\n');
    util::write_private_atomic(&path.join("manifest.json"), text.as_bytes())?;
    Ok(json!({"dataset_id": ds.dataset_id, "digest": ds.digest, "case_count": ds.cases.len(), "prior_digest": prior, "changed": prior.as_deref() != Some(ds.digest.as_str())}))
}
