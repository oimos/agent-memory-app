//! Claude Code transcript adapter (JSONL). The record layout is treated as an adapter,
//! not a stable public contract: unknown record types are preserved and reported.

use crate::util;
use serde_json::Value;

pub const ADAPTER: &str = "claude-code-jsonl-v1";

#[derive(Debug, Clone, Default)]
pub struct UsageVec {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct Parsed {
    pub kind: String,
    pub role: Option<String>,
    pub text: String,
    pub tool_name: Option<String>,
    pub model: Option<String>,
    pub uuid: Option<String>,
    pub parent_uuid: Option<String>,
    pub ts: Option<String>,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub usage: Option<UsageVec>,
    /// Dedup key for usage (message id + request id) — streamed records repeat it.
    pub usage_key: Option<String>,
    pub tool_uses: Vec<(String, String, bool)>,
    pub tool_result_ids: Vec<String>,
    pub is_sidechain: bool,
    pub known_type: bool,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(|x| x.to_string())
}

/// CCMEM subcommands whose output is retrieved memory (search results, evidence, context).
const CCMEM_RETRIEVAL_SUBCOMMANDS: [&str; 10] = ["search", "read", "context", "remember", "feedback", "topics", "search-history", "status", "stats", "usage"];

/// True when a shell command invokes a CCMEM retrieval subcommand anywhere in it — also in
/// compound commands (`ls; ccmem search ...`, `for q in ...; do ccmem search "$q"; done`,
/// `'/path/to/ccmem' --json read ...`). Mentions such as `rg ccmem src` or `ccmem-pilot` are not.
pub fn shell_invokes_ccmem(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let mut from = 0;
    while let Some(i) = cmd[from..].find("ccmem").map(|i| i + from) {
        from = i + 5;
        let before_ok = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b'`' | b'\'' | b'"' | b'/' | b'{' | b'$');
        if !before_ok {
            continue;
        }
        // `/ccmem` must be the last path component of an executable path, not `dir/ccmem/x`.
        let rest = &cmd[i + 5..];
        let rest = rest.trim_start_matches(['\'', '"']);
        if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
            continue;
        }
        // The subcommand may follow global flags (`--json`, `--project X`).
        let mut words = rest.split_whitespace().map(|w| w.trim_matches(['\'', '"']));
        for _ in 0..5 {
            match words.next() {
                Some(w) if CCMEM_RETRIEVAL_SUBCOMMANDS.contains(&w) => return true,
                Some(w) if w.starts_with('-') || !w.chars().any(|c| matches!(c, ';' | '|' | '&')) => continue,
                _ => break,
            }
        }
    }
    false
}

fn is_ccmem_command(input: &Value) -> bool {
    input.get("command").and_then(|c| c.as_str()).map(shell_invokes_ccmem).unwrap_or(false)
}

fn content_text(v: &Value, out: &mut String) {
    match v {
        Value::String(t) => out.push_str(t),
        Value::Array(a) => {
            for x in a {
                if let Some(t) = x.get("text").and_then(|t| t.as_str()) {
                    out.push_str(t);
                    out.push('\n');
                } else if let Value::String(t) = x {
                    out.push_str(t);
                    out.push('\n');
                }
            }
        }
        _ => {}
    }
}

/// Parse one complete transcript line (without terminator). Returns None for invalid JSON.
pub fn parse_line(line: &str) -> Option<Parsed> {
    let v: Value = serde_json::from_str(line).ok()?;
    let mut p = Parsed {
        uuid: s(&v, "uuid"),
        parent_uuid: s(&v, "parentUuid"),
        ts: s(&v, "timestamp").and_then(|t| util::normalize_ts(&t)),
        session_id: s(&v, "sessionId"),
        cwd: s(&v, "cwd"),
        is_sidechain: v.get("isSidechain").and_then(|b| b.as_bool()).unwrap_or(false),
        ..Default::default()
    };
    let typ = s(&v, "type").unwrap_or_default();
    let mut text = String::new();
    match typ.as_str() {
        "user" | "assistant" => {
            p.known_type = true;
            let msg = v.get("message").cloned().unwrap_or(Value::Null);
            p.role = s(&msg, "role").or(Some(typ.clone()));
            p.model = s(&msg, "model");
            let mut kinds: Vec<&str> = Vec::new();
            match msg.get("content") {
                Some(Value::String(t)) => {
                    text.push_str(t);
                    kinds.push(if typ == "user" { "user_prompt" } else { "assistant_text" });
                }
                Some(Value::Array(blocks)) => {
                    for b in blocks {
                        match b.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                            "text" => {
                                if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                                    text.push_str(t);
                                    text.push('\n');
                                }
                                kinds.push(if typ == "user" { "user_prompt" } else { "assistant_text" });
                            }
                            "tool_use" => {
                                let name = s(b, "name").unwrap_or_else(|| "unknown".into());
                                let input = b.get("input").cloned().unwrap_or(Value::Null);
                                let is_cc = is_ccmem_command(&input);
                                if let Some(id) = s(b, "id") {
                                    p.tool_uses.push((id, name.clone(), is_cc));
                                }
                                text.push_str(&format!("[tool_use {name}] "));
                                text.push_str(&input.to_string());
                                text.push('\n');
                                p.tool_name.get_or_insert(name);
                                kinds.push("tool_use");
                            }
                            "tool_result" => {
                                if let Some(id) = s(b, "tool_use_id") {
                                    p.tool_result_ids.push(id);
                                }
                                if b.get("is_error").and_then(|x| x.as_bool()) == Some(true) {
                                    text.push_str("[tool_error] ");
                                    kinds.push("tool_error");
                                } else {
                                    kinds.push("tool_result");
                                }
                                if let Some(c) = b.get("content") {
                                    content_text(c, &mut text);
                                }
                                text.push('\n');
                            }
                            // Thinking/redacted blocks are not indexed (no hidden reasoning capture).
                            "thinking" | "redacted_thinking" => {}
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            p.kind = if kinds.contains(&"tool_error") {
                "tool_error"
            } else if kinds.contains(&"tool_result") {
                "tool_result"
            } else if kinds.contains(&"tool_use") {
                "tool_use"
            } else if let Some(k) = kinds.first() {
                k
            } else if typ == "user" {
                "user_prompt"
            } else {
                "assistant_text"
            }
            .to_string();
            if let Some(u) = msg.get("usage") {
                let g = |k: &str| u.get(k).and_then(|x| x.as_i64());
                p.usage = Some(UsageVec { input: g("input_tokens"), output: g("output_tokens"), cache_read: g("cache_read_input_tokens"), cache_write: g("cache_creation_input_tokens") });
                let mid = s(&msg, "id").unwrap_or_default();
                let rid = s(&v, "requestId").unwrap_or_default();
                if !mid.is_empty() || !rid.is_empty() {
                    p.usage_key = Some(format!("{mid}|{rid}"));
                }
            }
        }
        "summary" => {
            p.known_type = true;
            p.kind = "summary".into();
            text.push_str(&s(&v, "summary").unwrap_or_default());
        }
        "system" => {
            p.known_type = true;
            p.kind = "system".into();
            text.push_str(&s(&v, "content").unwrap_or_default());
        }
        other => {
            // Preserve unknown types without interpreting them.
            p.kind = "unknown".into();
            p.role = Some(other.to_string());
        }
    }
    p.text = text.trim_end().to_string();
    Some(p)
}

/// Bounded header probe: find first sessionId / cwd in the first lines of a transcript.
pub fn probe_header(bytes: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let mut sid = None;
    let mut cwd = None;
    let mut first_ts = None;
    for line in bytes.split(|b| *b == b'\n').take(200) {
        let Ok(t) = std::str::from_utf8(line) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(t) else { continue };
        if sid.is_none() {
            sid = s(&v, "sessionId");
        }
        if cwd.is_none() {
            cwd = s(&v, "cwd");
        }
        if first_ts.is_none() {
            first_ts = s(&v, "timestamp");
        }
        if sid.is_some() && cwd.is_some() {
            break;
        }
    }
    (sid, cwd, first_ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_user_assistant_tools() {
        let u = r#"{"type":"user","sessionId":"s1","cwd":"/x","uuid":"u1","timestamp":"2026-10-01T00:00:00Z","message":{"role":"user","content":"JWT 認証を確認"}}"#;
        let p = parse_line(u).unwrap();
        assert_eq!(p.kind, "user_prompt");
        assert!(p.text.contains("認証"));
        assert_eq!(p.ts.as_deref(), Some("2026-10-01T00:00:00.000Z"));

        let a = r#"{"type":"assistant","requestId":"r1","message":{"id":"m1","role":"assistant","model":"claude-x","content":[{"type":"thinking","thinking":"secret"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ccmem search foo"}}],"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100}}}"#;
        let p = parse_line(a).unwrap();
        assert_eq!(p.kind, "tool_use");
        assert!(!p.text.contains("secret"));
        assert!(p.tool_uses[0].2);
        assert_eq!(p.usage.as_ref().unwrap().cache_read, Some(100));
        assert_eq!(p.usage_key.as_deref(), Some("m1|r1"));

        let r = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":[{"type":"text","text":"boom"}]}]}}"#;
        let p = parse_line(r).unwrap();
        assert_eq!(p.kind, "tool_error");
        assert_eq!(p.tool_result_ids, vec!["t1".to_string()]);
    }

    // Regression (pilot 2026-12-28): compound commands issued by Claude Code were not flagged,
    // so CCMEM's own search commands and their output outranked the historical event.
    #[test]
    fn detects_ccmem_in_compound_shell_commands() {
        for c in [
            "ccmem search foo",
            "ls -la; ccmem search \"price_cents_v3\" --limit 5 --max-tokens 1500; ccmem search \"価格カラム 移行 在庫\"",
            "for q in \"設計判断\" \"原価\"; do echo \"== $q\"; ccmem search \"$q\" --limit 5; done; ls",
            "'/Users/u/.local/bin/ccmem' --json read --event evt-1 --around 5",
            "cd /p && ccmem --project p1 context --max-tokens 1500",
            "\"ccmem\" search x",
        ] {
            assert!(shell_invokes_ccmem(c), "should detect: {c}");
        }
        for c in ["rg ccmem src", "ls ~/Dev/ccmem-pilot", "cat ccmem.toml", "cargo build -p ccmem", "ls /x/ccmem/search", "ccmem sync --all"] {
            assert!(!shell_invokes_ccmem(c), "should not detect: {c}");
        }
    }

    #[test]
    fn unknown_and_invalid() {
        assert!(parse_line("{not json").is_none());
        let p = parse_line(r#"{"type":"future-thing","x":1}"#).unwrap();
        assert_eq!(p.kind, "unknown");
        assert!(!p.known_type);
    }
}
