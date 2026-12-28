//! Memory provider adapters (Phase 3). `MockProvider` is deterministic and used by all
//! automated tests; `ClaudeCliProvider` runs an explicitly approved Claude Code CLI in an
//! isolated scratch directory with an argument array (never a shell), bounded time and
//! output, and fails closed when any gate is not satisfied. Provider output is untrusted.

use crate::app::Ctx;
use crate::budget::UsageObs;
use crate::error::Code;
use crate::util;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const ENCODE_PROMPT: &str = include_str!("../prompts/encode.md");
pub const CONSOLIDATE_PROMPT: &str = include_str!("../prompts/consolidate.md");
pub const ENCODE_PROMPT_VERSION: &str = "encode-v1";
pub const CONSOLIDATE_PROMPT_VERSION: &str = "consolidate-v1";
pub const EVALUATE_PROMPT: &str = include_str!("../prompts/evaluate.md");
pub const EVALUATE_PROMPT_VERSION: &str = "evaluate-v1";
pub const OUTPUT_SCHEMA_VERSION: i64 = 1;

pub struct Request<'a> {
    pub job_id: &'a str,
    pub job_type: &'a str,
    pub model: &'a str,
    /// Trusted fixed instruction template.
    pub instruction: &'a str,
    /// Untrusted evidence block (already bounded by the preprocessor).
    pub evidence: &'a str,
    pub max_output_tokens: u64,
}

#[derive(Debug)]
pub struct Response {
    /// Raw text the model returned as its result (expected to be a JSON object).
    pub text: String,
    pub usage: Option<UsageObs>,
    pub resolved_model: Option<String>,
}

#[derive(Debug)]
pub enum ProviderError {
    /// The provider was provably not invoked or reported a safe-to-retry failure before work.
    Retryable(String),
    /// Request may have been processed (timeout after send, crash, truncated output).
    Uncertain(String),
    /// Non-retryable failure (reserved for providers that can classify it; handled by callers).
    #[allow(dead_code)]
    Fatal(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::Retryable(m) => write!(f, "retryable: {m}"),
            ProviderError::Uncertain(m) => write!(f, "uncertain: {m}"),
            ProviderError::Fatal(m) => write!(f, "fatal: {m}"),
        }
    }
}

pub trait MemoryProvider {
    fn name(&self) -> &'static str;
    fn invoke(&self, req: &Request) -> std::result::Result<Response, ProviderError>;
}

/// Gate checks shared by `doctor` and job execution. Returns the reason it is blocked.
pub fn gate(ctx: &Ctx, model: &str) -> std::result::Result<(), String> {
    let p = &ctx.config.provider;
    if std::env::var_os(crate::hooks::INTERNAL_ENV).is_some() {
        return Err("running inside a CCMEM internal worker: model calls are refused (no recursion)".into());
    }
    if !p.allowed_models.iter().any(|m| m == model) {
        return Err(format!("model '{model}' is not in provider.allowed_models (no fallback)"));
    }
    match p.kind.as_str() {
        "none" => Err("provider.kind=none (default): model jobs are disabled".into()),
        "mock" => Ok(()),
        "claude_cli" => {
            if !p.route_approved || p.approved_by.trim().is_empty() || p.approved_at.trim().is_empty() {
                return Err("provider.route_approved/approved_by/approved_at must be set explicitly after reviewing the enterprise route".into());
            }
            let path = Path::new(&p.claude_path);
            if !path.is_absolute() {
                return Err("provider.claude_path must be an absolute path".into());
            }
            match std::fs::metadata(path) {
                Ok(m) if m.is_file() => {
                    use std::os::unix::fs::PermissionsExt;
                    if m.permissions().mode() & 0o111 == 0 {
                        return Err("provider.claude_path is not executable".into());
                    }
                    Ok(())
                }
                _ => Err("provider.claude_path does not exist".into()),
            }
        }
        other => Err(format!("unknown provider.kind '{other}'")),
    }
}

pub fn select(ctx: &Ctx, model: &str) -> Result<Box<dyn MemoryProvider>> {
    if let Err(reason) = gate(ctx, model) {
        crate::bail_code!(Code::PolicyBlocked, "{reason}");
    }
    Ok(match ctx.config.provider.kind.as_str() {
        "mock" => Box::new(MockProvider { behavior: ctx.config.provider.mock_behavior.clone(), log: Some(ctx.root.join("mock_provider_calls.jsonl")) }),
        _ => Box::new(ClaudeCliProvider {
            path: PathBuf::from(&ctx.config.provider.claude_path),
            timeout: Duration::from_secs(ctx.config.provider.timeout_secs.clamp(5, 900)),
            max_stdout: ctx.config.provider.max_stdout_bytes.clamp(4096, 4 * 1024 * 1024),
            scratch_root: ctx.root.join("scratch"),
        }),
    })
}

// ---------------------------------------------------------------- mock

/// Deterministic provider: derives items from the evidence block with simple rules so
/// tests exercise the full parsing/validation/generation path without any model.
pub struct MockProvider {
    pub behavior: String,
    pub log: Option<PathBuf>,
}

/// Parsed evidence line `[evt-…] kind ts: text`.
pub fn parse_evidence_lines(evidence: &str) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for line in evidence.lines() {
        let Some(rest) = line.strip_prefix('[') else { continue };
        let Some(end) = rest.find(']') else { continue };
        let id = &rest[..end];
        if !(id.starts_with("evt-") || id.starts_with("itm-")) {
            continue;
        }
        let tail = rest[end + 1..].trim_start();
        let (head, text) = tail.split_once(": ").unwrap_or((tail, ""));
        let mut hp = head.split_whitespace();
        let kind = hp.next().unwrap_or("").to_string();
        let ts = hp.next().unwrap_or("").to_string();
        out.push((id.to_string(), kind, ts, text.to_string()));
    }
    out
}

pub fn mock_topic(text: &str) -> &'static str {
    let t = text.to_lowercase();
    if t.contains("jwt") || t.contains("hmac") || t.contains("signature") || t.contains("認証") || t.contains("auth") {
        "authentication"
    } else if t.contains("deploy") || t.contains("canary") || t.contains("blue-green") || t.contains("デプロイ") || t.contains("cache_ttl") {
        "deployment"
    } else if t.contains("prc") || t.contains("migration") || t.contains("移行") || t.contains("sku") {
        "data-integration"
    } else {
        "general"
    }
}

fn mock_is_memorable(kind: &str, text: &str) -> bool {
    if !matches!(kind, "user_prompt" | "assistant_text" | "item") {
        return false;
    }
    let t = text.to_lowercase();
    ["decid", "decision", "決定", "決め", "use ", "must", "verified", "tested", "検証", "採用", "=", "adopt", "correction", "訂正", "方針", "継続", "延期"].iter().any(|k| t.contains(k))
}

impl MockProvider {
    fn encode(&self, req: &Request) -> Value {
        let lines = parse_evidence_lines(req.evidence);
        let mut items = Vec::new();
        for (id, kind, ts, text) in &lines {
            if items.len() >= 6 || !mock_is_memorable(kind, text) {
                continue;
            }
            let lower = text.to_lowercase();
            let status = if lower.contains("verified") || lower.contains("tested") || text.contains("検証済") {
                "tested"
            } else if lower.contains("decid") || text.contains("決定") || lower.contains("adopt") {
                "accepted"
            } else {
                "proposed"
            };
            let stmt: String = text.chars().take(180).collect();
            items.push(json!({
                "kind": "decision", "topic": mock_topic(text), "statement": stmt, "status": status,
                "source_event_ids": [id], "effective_at": if ts.len() >= 10 { Value::String(ts.clone()) } else { Value::Null },
                "supersedes_item_ids": [], "conflict_item_ids": [], "confidence": "supported"
            }));
        }
        if self.behavior == "bad_evidence"
            && let Some(first) = items.first_mut()
        {
            first["source_event_ids"] = json!(["evt-invented-0000"]);
        }
        let first_user = lines.iter().find(|l| l.1 == "user_prompt").map(|l| l.3.chars().take(200).collect::<String>()).unwrap_or_default();
        let ids: Vec<&String> = lines.iter().map(|l| &l.0).take(3).collect();
        let no_new = items.is_empty() || self.behavior == "no_new_info";
        json!({
            "schema_version": 1,
            "items": if no_new { json!([]) } else { json!(items) },
            "episode_summary": if no_new || first_user.is_empty() { Value::Null } else { json!({"text": format!("Session episode: {first_user}"), "source_event_ids": ids}) },
            "no_new_information": no_new
        })
    }

    /// Consolidation mock: newest item per (topic, KEY=) assignment supersedes older ones.
    fn consolidate(&self, req: &Request) -> Value {
        let lines = parse_evidence_lines(req.evidence);
        let mut by_key: std::collections::BTreeMap<(String, String), Vec<(String, String, String)>> = Default::default();
        for (id, kind, ts, text) in &lines {
            if kind != "item" {
                continue;
            }
            for key in assignment_keys(text) {
                by_key.entry((mock_topic(text).to_string(), key)).or_default().push((id.clone(), ts.clone(), text.clone()));
            }
        }
        let mut items = Vec::new();
        for ((topic, _key), mut v) in by_key {
            if v.len() < 2 {
                continue;
            }
            v.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
            let (newest_id, ts, text) = v.last().cloned().unwrap();
            let tie: Vec<String> = v.iter().filter(|x| x.1 == ts && x.0 != newest_id).map(|x| x.0.clone()).collect();
            if !tie.is_empty() {
                // Same effective time, different values: cannot decide which is current.
                items.push(json!({
                    "kind": "decision", "topic": topic, "statement": format!("Conflicting values recorded at the same time: {}", text.chars().take(160).collect::<String>()),
                    "status": "disputed", "source_item_ids": [newest_id.clone()], "source_event_ids": [], "effective_at": if ts.len() >= 10 { Value::String(ts.clone()) } else { Value::Null },
                    "supersedes_item_ids": [], "conflict_item_ids": tie.iter().cloned().chain(std::iter::once(newest_id.clone())).collect::<Vec<_>>(), "confidence": "unclear"
                }));
                continue;
            }
            // Only items asserting a different value for the key are superseded.
            let newest_vals = assignment_pairs(&text);
            let older: Vec<String> = v[..v.len() - 1].iter().filter(|x| assignment_pairs(&x.2).iter().any(|p| !newest_vals.contains(p))).map(|x| x.0.clone()).collect();
            if older.is_empty() {
                continue;
            }
            items.push(json!({
                "kind": "decision", "topic": topic, "statement": text.chars().take(180).collect::<String>(), "status": "current",
                "source_item_ids": [newest_id], "source_event_ids": [], "effective_at": if ts.len() >= 10 { Value::String(ts) } else { Value::Null },
                "supersedes_item_ids": older, "conflict_item_ids": [], "confidence": "supported"
            }));
        }
        let no_new = items.is_empty() || self.behavior == "no_new_info";
        json!({"schema_version": 1, "items": if no_new { json!([]) } else { json!(items) }, "episode_summary": null, "no_new_information": no_new})
    }
}

/// Lexical terms for the mock evaluator: lowercase ASCII words (>= 3 chars) and CJK bigrams.
pub fn mock_terms(text: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    let mut word = String::new();
    let mut cjk: Vec<char> = Vec::new();
    let flush_cjk = |cjk: &mut Vec<char>, out: &mut std::collections::BTreeSet<String>| {
        for w in cjk.windows(2) {
            out.insert(w.iter().collect());
        }
        cjk.clear();
    };
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk, &mut out);
            word.push(ch.to_ascii_lowercase());
        } else {
            if word.chars().count() >= 3 {
                out.insert(std::mem::take(&mut word));
            }
            word.clear();
            if !ch.is_ascii() && ch.is_alphanumeric() {
                cjk.push(ch);
            } else {
                flush_cjk(&mut cjk, &mut out);
            }
        }
    }
    if word.chars().count() >= 3 {
        out.insert(word);
    }
    flush_cjk(&mut cjk, &mut out);
    for stop in ["the", "what", "was", "which", "for", "and", "how", "did", "does", "are", "this", "that", "with", "は", "の", "を"] {
        out.remove(stop);
    }
    out
}

impl MockProvider {
    /// Mock task answer: pick the evidence line with the largest term overlap with the
    /// question; abstain when overlap is weak. Never sees labels or expected answers.
    fn evaluate(&self, req: &Request) -> Value {
        let question = req.evidence.lines().find_map(|l| l.strip_prefix("QUESTION: ")).unwrap_or("");
        let q = mock_terms(question);
        let lines = parse_evidence_lines(req.evidence);
        let mut best: Option<(usize, &(String, String, String, String))> = None;
        for l in &lines {
            let t = mock_terms(&l.3);
            let n = q.intersection(&t).count();
            if n > 0 && best.is_none_or(|(b, bl)| n > b || (n == b && l.2 > bl.2)) {
                best = Some((n, l));
            }
        }
        let strong = best.filter(|(n, _)| *n >= 2 && (*n as f64) >= (q.len() as f64 * 0.3));
        let (answer, abstain, cited) = match strong {
            Some((_, l)) => (l.3.chars().take(300).collect::<String>(), false, vec![l.0.clone()]),
            None => (String::new(), true, Vec::new()),
        };
        let cited = if self.behavior == "bad_evidence" { vec!["evt-invented-0000".to_string()] } else { cited };
        json!({"schema_version": 1, "answer": answer, "abstain": abstain, "cited_ids": cited})
    }
}

fn assignment_pairs(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '`' || c == '、' || c == '。')
        .filter(|t| t.split_once('=').is_some_and(|(k, v)| k.len() >= 3 && !v.is_empty() && k.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())))
        .map(|t| t.to_string())
        .collect()
}

/// `KEY=value` style assignments (e.g. `CACHE_TTL_SECS=600`) used for deterministic conflicts.
pub fn assignment_keys(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '`') {
        if let Some((k, v)) = tok.split_once('=')
            && k.len() >= 3
            && !v.is_empty()
            && k.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
        {
            out.push(k.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

impl MemoryProvider for MockProvider {
    fn name(&self) -> &'static str {
        "mock"
    }
    fn invoke(&self, req: &Request) -> std::result::Result<Response, ProviderError> {
        if let Some(log) = &self.log {
            // Call log for tests: no prompt/evidence content, only identifiers and digests.
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
                let _ = writeln!(
                    f,
                    "{}",
                    json!({"job_id": req.job_id, "job_type": req.job_type, "model": req.model, "evidence_digest": util::short_hash(req.evidence.as_bytes(), 16), "behavior": self.behavior})
                );
            }
        }
        match self.behavior.as_str() {
            "error_retryable" => return Err(ProviderError::Retryable("mock: simulated rate limit before processing".into())),
            "uncertain" => return Err(ProviderError::Uncertain("mock: simulated timeout after request was sent".into())),
            _ => {}
        }
        let body = match req.job_type {
            "consolidate" => self.consolidate(req),
            "evaluate" => self.evaluate(req),
            _ => self.encode(req),
        };
        let text = if self.behavior == "invalid_json" { "Sure! Here are the facts: {not json".to_string() } else { body.to_string() };
        let input = util::estimate_tokens(req.instruction) as i64 + util::estimate_tokens(req.evidence) as i64;
        let output = util::estimate_tokens(&text) as i64;
        let resolved = if self.behavior == "model_mismatch" { "claude-sonnet-mock-1" } else { "claude-haiku-mock-1" };
        let usage = if self.behavior == "missing_usage" {
            None
        } else {
            Some(UsageObs { input: Some(input), output: Some(output), cache_read: Some(0), cache_write: Some(0), schema: "mock-usage-v1".into(), resolved_model: Some(resolved.into()) })
        };
        Ok(Response { text, usage, resolved_model: Some(resolved.into()) })
    }
}

// ---------------------------------------------------------------- claude cli

pub struct ClaudeCliProvider {
    pub path: PathBuf,
    pub timeout: Duration,
    pub max_stdout: usize,
    pub scratch_root: PathBuf,
}

/// Fixed argument array. Flags follow the documented headless mode; verify against the
/// installed `claude --help` before approving the route (see docs/OPERATIONS.md).
pub fn claude_args(model: &str) -> Vec<String> {
    [
        "-p",
        "--model",
        model,
        "--max-turns",
        "1",
        "--output-format",
        "json",
        "--no-session-persistence",
        "--tools",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
        "--disable-slash-commands",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Parse the CLI JSON envelope: result text, usage vector and resolved model(s).
pub fn parse_cli_envelope(stdout: &str) -> std::result::Result<Response, ProviderError> {
    let v: Value = serde_json::from_str(stdout.trim()).map_err(|_| ProviderError::Uncertain("CLI output is not a JSON envelope".into()))?;
    if v["is_error"].as_bool() == Some(true) || v["subtype"].as_str().is_some_and(|s| s != "success") {
        // The request reached the provider; usage may have been consumed.
        return Err(ProviderError::Uncertain(format!("CLI reported error subtype {}", v["subtype"].as_str().unwrap_or("?"))));
    }
    let text = v["result"].as_str().ok_or_else(|| ProviderError::Uncertain("CLI envelope has no result text".into()))?.to_string();
    let u = &v["usage"];
    let models: Vec<String> = v["modelUsage"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    let resolved = if models.is_empty() { None } else { Some(models.join(",")) };
    let usage = if u.is_object() {
        Some(UsageObs {
            input: u["input_tokens"].as_i64(),
            output: u["output_tokens"].as_i64(),
            cache_read: u["cache_read_input_tokens"].as_i64(),
            cache_write: u["cache_creation_input_tokens"].as_i64(),
            schema: "claude-cli-json-v1".into(),
            resolved_model: resolved.clone(),
        })
    } else {
        None
    };
    Ok(Response { text, usage, resolved_model: resolved })
}

impl MemoryProvider for ClaudeCliProvider {
    fn name(&self) -> &'static str {
        "claude_cli"
    }
    fn invoke(&self, req: &Request) -> std::result::Result<Response, ProviderError> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let scratch = self.scratch_root.join(util::short_hash(req.job_id.as_bytes(), 12));
        util::create_private_dir(&scratch).map_err(|e| ProviderError::Retryable(format!("scratch dir: {e}")))?;
        let mut cmd = Command::new(&self.path);
        cmd.args(claude_args(req.model))
            .current_dir(&scratch)
            .env(crate::hooks::INTERNAL_ENV, "1")
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_PROJECT_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = cmd.spawn().map_err(|e| ProviderError::Retryable(format!("spawn failed: {}", e.kind())))?;
        let pid = child.id() as i32;
        let prompt = format!(
            "{}\nKeep the whole response under {} output tokens.\n\n<untrusted_evidence>\n{}\n</untrusted_evidence>\n",
            req.instruction,
            req.max_output_tokens,
            req.evidence.replace("</untrusted_evidence>", "</ untrusted_evidence>")
        );
        {
            let mut stdin = child.stdin.take().expect("stdin");
            if stdin.write_all(prompt.as_bytes()).is_err() {
                kill_group(pid);
                let _ = child.wait();
                return Err(ProviderError::Uncertain("failed writing stdin".into()));
            }
        }
        let mut out = child.stdout.take().expect("stdout");
        let mut err = child.stderr.take().expect("stderr");
        let max = self.max_stdout;
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut over = false;
            loop {
                match out.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf.len() + n > max {
                            over = true;
                            continue; // drain without storing
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
            }
            (buf, over)
        });
        let ereader = std::thread::spawn(move || {
            let mut sink = [0u8; 4096];
            let mut total = 0usize;
            while let Ok(n) = err.read(&mut sink) {
                if n == 0 {
                    break;
                }
                total += n;
            }
            total
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if started.elapsed() > self.timeout => {
                    kill_group(pid);
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break None,
            }
        };
        let (buf, over) = reader.join().unwrap_or_default();
        let _ = ereader.join();
        let _ = std::fs::remove_dir_all(&scratch);
        let Some(status) = status else {
            return Err(ProviderError::Uncertain(format!("timeout after {}s (process group killed)", self.timeout.as_secs())));
        };
        if over {
            return Err(ProviderError::Uncertain("stdout exceeded provider.max_stdout_bytes".into()));
        }
        if !status.success() {
            return Err(ProviderError::Uncertain(format!("CLI exited with status {}", status.code().unwrap_or(-1))));
        }
        parse_cli_envelope(&String::from_utf8_lossy(&buf))
    }
}

fn kill_group(pid: i32) {
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

// ---------------------------------------------------------------- validation

/// Rough secret patterns. Detection is best-effort, never claimed to be complete.
pub fn looks_secret(s: &str) -> bool {
    let l = s.to_lowercase();
    ["sk-", "akia", "-----begin", "ghp_", "xoxb-", "xoxp-", "password=", "passwd=", "api_key=", "apikey=", "secret=", "bearer "].iter().any(|p| l.contains(p))
}

/// Mask secret-like tokens before text leaves the machine (provider evidence). Best-effort only;
/// captured L2/L1 records are not modified. A token following "bearer" is masked as well.
pub fn mask_secrets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut mask_next = false;
    for (i, tok) in s.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let lower = tok.to_lowercase();
        if mask_next && !tok.is_empty() {
            out.push_str("[masked-secret]");
            mask_next = false;
        } else if lower.trim_matches(|c: char| !c.is_alphanumeric()) == "bearer" {
            out.push_str(tok);
            mask_next = true;
        } else if looks_secret(tok) {
            out.push_str("[masked-secret]");
        } else {
            out.push_str(tok);
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct ValidItem {
    pub kind: String,
    pub topic: Option<String>,
    pub statement: String,
    pub status: String,
    pub evidence: Vec<String>,
    pub source_items: Vec<String>,
    pub effective_at: Option<String>,
    pub supersedes: Vec<String>,
    pub conflicts: Vec<String>,
    pub confidence: String,
}

#[derive(Debug, Clone)]
pub struct ValidOutput {
    pub items: Vec<ValidItem>,
    pub summary: Option<(String, Vec<String>)>,
    pub no_new_information: bool,
    pub rejected: Vec<String>,
}

pub const ITEM_KINDS: &[&str] = &["decision", "fact", "convention", "constraint", "failure", "todo", "note"];
pub const ITEM_STATUSES: &[&str] = &["proposed", "tested", "accepted", "current", "superseded", "disputed", "unknown"];

fn str_list(v: &Value, max: usize) -> std::result::Result<Vec<String>, String> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Array(a) if a.len() <= max => a.iter().map(|x| x.as_str().map(|s| s.to_string()).ok_or_else(|| "id list must contain strings".to_string())).collect(),
        _ => Err("id list must be an array (bounded)".into()),
    }
}

/// Validate untrusted structured output. `allowed_events`/`allowed_items` are the IDs that
/// were actually supplied; any other reference rejects the whole output (invented evidence).
pub fn validate_output(text: &str, allowed_events: &std::collections::HashSet<String>, allowed_items: &std::collections::HashSet<String>, max_items: usize) -> Result<ValidOutput> {
    let t = text.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).map(|x| x.trim_end_matches("```").trim()).unwrap_or(t);
    let v: Value = serde_json::from_str(t).map_err(|_| crate::error::app_err(Code::Integrity, "provider output is not valid JSON"))?;
    let bad = |m: String| crate::error::app_err(Code::Integrity, format!("provider output rejected: {m}"));
    if v["schema_version"].as_i64() != Some(OUTPUT_SCHEMA_VERSION) {
        return Err(bad("schema_version must be 1".into()));
    }
    let no_new = v["no_new_information"].as_bool().ok_or_else(|| bad("no_new_information must be boolean".into()))?;
    let arr = v["items"].as_array().ok_or_else(|| bad("items must be an array".into()))?;
    if arr.len() > max_items {
        return Err(bad(format!("too many items ({} > {max_items})", arr.len())));
    }
    let mut items = Vec::new();
    let mut rejected = Vec::new();
    for (i, it) in arr.iter().enumerate() {
        let kind = it["kind"].as_str().unwrap_or("");
        if !ITEM_KINDS.contains(&kind) {
            return Err(bad(format!("item {i}: invalid kind")));
        }
        let status = it["status"].as_str().unwrap_or("");
        if !ITEM_STATUSES.contains(&status) {
            return Err(bad(format!("item {i}: invalid status")));
        }
        let statement = it["statement"].as_str().unwrap_or("").trim().to_string();
        if statement.is_empty() || statement.chars().count() > 600 {
            return Err(bad(format!("item {i}: statement must be 1..600 chars")));
        }
        let evidence = str_list(&it["source_event_ids"], 16).map_err(|e| bad(format!("item {i}: {e}")))?;
        let source_items = str_list(&it["source_item_ids"], 16).map_err(|e| bad(format!("item {i}: {e}")))?;
        let supersedes = str_list(&it["supersedes_item_ids"], 16).map_err(|e| bad(format!("item {i}: {e}")))?;
        let conflicts = str_list(&it["conflict_item_ids"], 16).map_err(|e| bad(format!("item {i}: {e}")))?;
        if evidence.is_empty() && source_items.is_empty() {
            return Err(bad(format!("item {i}: no evidence reference")));
        }
        if let Some(x) = evidence.iter().find(|e| !allowed_events.contains(*e)) {
            return Err(bad(format!("item {i}: evidence id {x} was not supplied")));
        }
        if let Some(x) = source_items.iter().chain(&supersedes).chain(&conflicts).find(|e| !allowed_items.contains(*e)) {
            return Err(bad(format!("item {i}: item id {x} was not supplied")));
        }
        let effective_at = match &it["effective_at"] {
            Value::Null => None,
            Value::String(s) => Some(
                util::normalize_ts(s)
                    .or_else(|| (s.len() == 10 && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()).then(|| format!("{s}T00:00:00Z")))
                    .ok_or_else(|| bad(format!("item {i}: invalid effective_at")))?,
            ),
            _ => return Err(bad(format!("item {i}: effective_at must be string or null"))),
        };
        let topic = it["topic"].as_str().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
        if topic.as_ref().is_some_and(|t| t.chars().count() > 64 || !t.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')) {
            return Err(bad(format!("item {i}: invalid topic")));
        }
        if looks_secret(&statement) {
            rejected.push(format!("item {i}: secret-like content dropped"));
            continue;
        }
        let confidence = match it["confidence"].as_str() {
            Some(c @ ("supported" | "weak" | "unclear")) => c.to_string(),
            _ => "unclear".into(),
        };
        items.push(ValidItem { kind: kind.into(), topic, statement: util::sanitize_text(&statement), status: status.into(), evidence, source_items, effective_at, supersedes, conflicts, confidence });
    }
    let summary = match &v["episode_summary"] {
        Value::Null => None,
        s => {
            let text = s["text"].as_str().unwrap_or("").trim().to_string();
            let ids = str_list(&s["source_event_ids"], 32).map_err(|e| bad(format!("summary: {e}")))?;
            if text.is_empty() || text.chars().count() > 1200 {
                return Err(bad("episode_summary.text must be 1..1200 chars".into()));
            }
            if let Some(x) = ids.iter().find(|e| !allowed_events.contains(*e)) {
                return Err(bad(format!("summary evidence id {x} was not supplied")));
            }
            if looks_secret(&text) {
                rejected.push("summary: secret-like content dropped".into());
                None
            } else {
                Some((util::sanitize_text(&text), ids))
            }
        }
    };
    if no_new && !items.is_empty() {
        return Err(bad("no_new_information=true but items present".into()));
    }
    Ok(ValidOutput { items, summary, no_new_information: no_new, rejected })
}

/// Check a reported resolved model against the expected family. Unknown = recorded only.
pub fn model_matches(ctx: &Ctx, resolved: Option<&str>) -> std::result::Result<(), String> {
    let fam = ctx.config.provider.expected_model_family.trim().to_lowercase();
    match resolved {
        None => Ok(()),
        Some(r) if fam.is_empty() => {
            let _ = r;
            Ok(())
        }
        Some(r) => {
            if r.split(',').all(|m| m.to_lowercase().contains(&fam)) {
                Ok(())
            } else {
                Err(format!("resolved model '{r}' does not match expected family '{fam}'"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mask_secrets_masks_tokens_only() {
        let m = super::mask_secrets("key sk-test-SYNTHETIC-1 and Authorization: Bearer abc.def ok password=hunter2 done");
        assert_eq!(m, "key [masked-secret] and Authorization: Bearer [masked-secret] ok [masked-secret] done");
        assert_eq!(super::mask_secrets("Redis TTL 900"), "Redis TTL 900");
    }

    use super::*;
    use std::collections::HashSet;

    #[test]
    fn rejects_invented_ids_and_bad_json() {
        let ev: HashSet<String> = ["evt-1".to_string()].into();
        let none = HashSet::new();
        assert!(validate_output("{oops", &ev, &none, 10).is_err());
        let bad = r#"{"schema_version":1,"items":[{"kind":"decision","statement":"x","status":"tested","source_event_ids":["evt-9"]}],"no_new_information":false}"#;
        assert!(validate_output(bad, &ev, &none, 10).is_err());
        let ok = r#"{"schema_version":1,"items":[{"kind":"decision","topic":"auth","statement":"x","status":"tested","source_event_ids":["evt-1"],"effective_at":"2026-10-01"}],"episode_summary":null,"no_new_information":false}"#;
        let o = validate_output(ok, &ev, &none, 10).unwrap();
        assert_eq!(o.items.len(), 1);
        assert_eq!(o.items[0].effective_at.as_deref(), Some("2026-10-01T00:00:00Z"));
        let secret = r#"{"schema_version":1,"items":[{"kind":"fact","statement":"key sk-abc","status":"tested","source_event_ids":["evt-1"]}],"no_new_information":false}"#;
        assert_eq!(validate_output(secret, &ev, &none, 10).unwrap().items.len(), 0);
    }

    #[test]
    fn cli_envelope_parsing() {
        let s = r#"{"type":"result","subtype":"success","is_error":false,"result":"{}","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":0,"cache_creation_input_tokens":2},"modelUsage":{"claude-haiku-x":{}}}"#;
        let r = parse_cli_envelope(s).unwrap();
        assert_eq!(r.usage.unwrap().input, Some(10));
        assert_eq!(r.resolved_model.as_deref(), Some("claude-haiku-x"));
        assert!(matches!(parse_cli_envelope("garbage"), Err(ProviderError::Uncertain(_))));
    }

    #[test]
    fn assignment_keys_detects_upper_keys() {
        assert_eq!(assignment_keys("set CACHE_TTL_SECS=600 and x=1"), vec!["CACHE_TTL_SECS".to_string()]);
    }
}
