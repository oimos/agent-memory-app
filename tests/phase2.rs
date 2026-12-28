//! Phase 2 acceptance: dashboard security, static report, export bundles, privacy sentinels.
mod common;
use common::*;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const SENT_B: &str = "SENTINEL_B_7731_PROJECT_B_ONLY";
const SECRET: &str = "sk-test-SYNTHETIC-DO-NOT-EXPORT-0001";

// ---------- minimal HTTP/1.1 client over a raw socket (no external deps) ----------
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}
impl Resp {
    fn h(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("non-JSON body ({}): {}", self.status, self.body))
    }
}
fn http(port: u16, method: &str, path: &str, extra: &[(&str, &str)]) -> Resp {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in extra {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    // bodies are small; strip chunked framing if present
    let body = if text.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_string() };
    Resp { status, headers, body }
}
fn dechunk(b: &str) -> String {
    let mut out = String::new();
    let mut rest = b;
    while let Some((sz, r)) = rest.split_once("\r\n") {
        let n = usize::from_str_radix(sz.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.push_str(&r[..n]);
        rest = &r[n + 2..];
    }
    out
}

struct Dash {
    child: Child,
    port: u16,
    url_path: String,
}
impl Drop for Dash {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn start_dash(e: &Env, idle: u64) -> Dash {
    let mut child = e.cmd(&e.a, &["--json", "dashboard", "--no-open", "--port", "0", "--idle-timeout-secs", &idle.to_string()]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    let v: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("bad startup line: {line}"));
    assert_eq!(v["event"], "listening");
    let url = v["url"].as_str().unwrap();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    let port = v["port"].as_u64().unwrap() as u16;
    let url_path = url.split_once(&format!(":{port}")).unwrap().1.to_string();
    Dash { child, port, url_path }
}
fn login(d: &Dash) -> String {
    let r = http(d.port, "GET", &d.url_path, &[]);
    assert_eq!(r.status, 303, "{}", r.body);
    let c = r.h("set-cookie").unwrap().to_string();
    assert!(c.contains("HttpOnly") && c.contains("SameSite=Strict"), "{c}");
    c.split(';').next().unwrap().to_string()
}
fn alias_of(e: &Env, p: &Path) -> String {
    e.ok(p, &["projects", "show"])["alias"].as_str().unwrap().to_string()
}

#[test]
fn p2_01_dashboard_auth_host_origin_headers() {
    let e = Env::enrolled();
    e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    let d = start_dash(&e, 60);
    let p = d.port;
    // unauthenticated
    assert_eq!(http(p, "GET", "/api/v1/projects", &[]).status, 401);
    assert_eq!(http(p, "GET", "/", &[]).status, 401);
    // wrong login code
    assert_eq!(http(p, "GET", "/login?code=deadbeef", &[]).status, 403);
    // DNS rebinding: foreign Host refused even before login
    assert_eq!(http(p, "GET", &d.url_path, &[("Host", "evil.example:80")]).status, 421);
    let cookie = login(&d);
    // login code is single-use
    assert_eq!(http(p, "GET", &d.url_path, &[]).status, 403);
    let ck = [("Cookie", cookie.as_str())];
    let r = http(p, "GET", "/api/v1/projects", &ck);
    assert_eq!(r.status, 200);
    let csp = r.h("content-security-policy").unwrap();
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'") && !csp.contains("unsafe-inline"), "{csp}");
    assert_eq!(r.h("x-frame-options"), Some("DENY"));
    assert_eq!(r.h("x-content-type-options"), Some("nosniff"));
    assert_eq!(r.h("referrer-policy"), Some("no-referrer"));
    assert_eq!(r.h("cache-control"), Some("no-store"));
    assert!(r.h("access-control-allow-origin").is_none());
    let v = r.json();
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"].as_array().unwrap().len(), 2);
    assert!(!r.body.contains(e.root().to_str().unwrap()), "no absolute paths in project list: {}", r.body);
    // cookie with a bad host / origin / cross-site / methods / long URI
    let bad_host = [("Cookie", cookie.as_str()), ("Host", "localhost.evil:1")];
    assert_eq!(http(p, "GET", "/api/v1/projects", &bad_host).status, 421);
    let bad_origin = [("Cookie", cookie.as_str()), ("Origin", "http://evil.example")];
    assert_eq!(http(p, "GET", "/api/v1/projects", &bad_origin).status, 403);
    let good_origin_s = format!("http://localhost:{p}");
    let good_origin = [("Cookie", cookie.as_str()), ("Origin", good_origin_s.as_str()), ("Host", &format!("localhost:{p}"))];
    assert_eq!(http(p, "GET", "/api/v1/projects", &good_origin).status, 200);
    let xsite = [("Cookie", cookie.as_str()), ("Sec-Fetch-Site", "cross-site")];
    assert_eq!(http(p, "GET", "/api/v1/projects", &xsite).status, 403);
    assert_eq!(http(p, "POST", "/api/v1/projects", &ck).status, 405);
    assert_eq!(http(p, "DELETE", "/api/v1/projects", &ck).status, 405);
    let long = format!("/api/v1/projects?x={}", "a".repeat(3000));
    assert_eq!(http(p, "GET", &long, &ck).status, 414);
    assert_eq!(http(p, "GET", "/api/v1/projects", &[("Cookie", "ccmem_session=forged")]).status, 401);
    // UI shell: no inline script, CSP applied
    let ui = http(p, "GET", "/", &ck);
    assert_eq!(ui.status, 200);
    assert!(ui.body.contains("<script src=\"/app.js\""), "{}", ui.body);
    assert!(!ui.body.contains("<script>"));
    assert!(ui.h("content-security-policy").is_some());
    let js = http(p, "GET", "/app.js", &ck);
    assert_eq!(js.status, 200);
    assert!(js.h("content-type").unwrap().starts_with("text/javascript"));
    assert!(!js.body.contains("innerHTML"), "fallback UI must not use innerHTML");
    // meta
    let m = http(p, "GET", "/api/v1/meta", &ck).json();
    assert_eq!(m["data"]["read_only"], true);
}

#[test]
fn p2_02_dashboard_api_scoping_pagination_and_errors() {
    let e = Env::enrolled();
    for q in ["AUTH_TIMEOUT_MS", "migration", "zzzznone", "認証"] {
        e.ok(&e.a, &["search", q]);
    }
    let a = alias_of(&e, &e.a);
    let d = start_dash(&e, 60);
    let cookie = login(&d);
    let ck = [("Cookie", cookie.as_str())];
    let g = |path: &str| http(d.port, "GET", path, &ck);
    for sec in ["overview", "retrieval", "usage", "health", "evaluations", "exports", "memory"] {
        let r = g(&format!("/api/v1/projects/{a}/{sec}"));
        assert_eq!(r.status, 200, "{sec}: {}", r.body);
        let v = r.json();
        assert_eq!(v["ok"], true);
        assert_eq!(v["schema_version"], 1);
        assert!(!r.body.contains(SENT_B), "{sec} leaked project B");
        assert!(!r.body.contains(e.root().to_str().unwrap()) || sec == "exports", "{sec} leaked an absolute path");
    }
    // pagination
    let r1 = g(&format!("/api/v1/projects/{a}/retrieval?limit=2")).json();
    assert_eq!(r1["data"]["ops"].as_array().unwrap().len(), 2);
    let cur = r1["data"]["next_cursor"].as_str().unwrap().to_string();
    let r2 = g(&format!("/api/v1/projects/{a}/retrieval?limit=2&cursor={cur}")).json();
    assert_eq!(r2["data"]["ops"].as_array().unwrap().len(), 2);
    assert_ne!(r1["data"]["ops"][0]["op_id"], r2["data"]["ops"][0]["op_id"]);
    assert_eq!(g(&format!("/api/v1/projects/{a}/retrieval?cursor=bogus")).status, 400);
    assert_eq!(g(&format!("/api/v1/projects/{a}/retrieval?from=not-a-date")).status, 400);
    // limit is capped
    let big = g(&format!("/api/v1/projects/{a}/memory?layer=L1&limit=100000")).json();
    assert!(big["data"]["rows"].as_array().unwrap().len() <= 200);
    // unknown project / endpoint / trace
    assert_eq!(g("/api/v1/projects/nope/overview").status, 404);
    assert_eq!(g(&format!("/api/v1/projects/{a}/nope")).status, 404);
    assert_eq!(g(&format!("/api/v1/projects/{a}/traces/trace-nope")).status, 404);
    // trace drilldown
    let tid = r1["data"]["ops"][0]["trace_id"].as_str().unwrap().to_string();
    let t = g(&format!("/api/v1/projects/{a}/traces/{tid}"));
    assert_eq!(t.status, 200, "{}", t.body);
    // L2 is metadata only
    let l2 = g(&format!("/api/v1/projects/{a}/memory?layer=L2")).json();
    assert_eq!(l2["data"]["raw_content_included"], false);
    assert!(!l2.to_string().contains(SECRET));
    assert_eq!(g(&format!("/api/v1/projects/{a}/memory?layer=bogus")).status, 400);
    // explicit human search in A cannot see B
    let s = g(&format!("/api/v1/projects/{a}/search?q={SENT_B}"));
    assert_eq!(s.status, 200, "{}", s.body);
    assert!(!s.body.contains(SENT_B.to_lowercase().as_str()) || s.json()["data"]["hits"].as_array().unwrap().is_empty());
    assert!(s.json()["data"]["hits"].as_array().unwrap().is_empty());
    let n = e.sqlite_count("a", "SELECT count(*) FROM retrieval_ops WHERE actor='human' AND command='search'");
    assert!(n >= 1, "dashboard search must be recorded as actor=human");
    assert_eq!(g(&format!("/api/v1/projects/{a}/search")).status, 400);
    let long_q = "x".repeat(201);
    assert_eq!(g(&format!("/api/v1/projects/{a}/search?q={long_q}")).status, 400);
    // evidence read
    let hit = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    let eid = hits(&hit)[0]["event_id"].as_str().unwrap().to_string();
    let ev = g(&format!("/api/v1/projects/{a}/evidence/{eid}"));
    assert_eq!(ev.status, 200, "{}", ev.body);
    // internal errors are generic (no paths)
    assert!(!g("/api/v1/projects/nope/overview").body.contains('/'.to_string().repeat(2).as_str()));
}

#[test]
fn p2_03_dashboard_idle_timeout_and_sigint() {
    let e = Env::enrolled();
    let mut d = start_dash(&e, 1);
    let t0 = Instant::now();
    let st = loop {
        if let Some(s) = d.child.try_wait().unwrap() {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(15), "dashboard did not stop on idle timeout");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(st.success());
    let mut out = String::new();
    d.child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    assert!(out.contains("idle_timeout"), "{out}");

    let mut d2 = start_dash(&e, 600);
    let cookie = login(&d2);
    assert_eq!(http(d2.port, "GET", "/api/v1/meta", &[("Cookie", cookie.as_str())]).status, 200);
    unsafe { libc::kill(d2.child.id() as i32, libc::SIGINT) };
    let t0 = Instant::now();
    let st = loop {
        if let Some(s) = d2.child.try_wait().unwrap() {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "no graceful stop on SIGINT");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(st.success(), "{st:?}");
    // non-loopback bind refused by config validation
    std::fs::write(e.data.join("config.toml"), "[dashboard]\nlisten_host = \"0.0.0.0\"\n").unwrap();
    let (code, _) = e.err(&e.a, &["dashboard", "--no-open"]);
    assert!(code == 2 || code == 4, "{code}");
}

#[test]
fn p2_04_static_report() {
    let e = Env::enrolled();
    // hostile strings reach the DB via a topic and a query (topic is shown in reports/dashboards)
    let r = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    let eid = hits(&r)[0]["event_id"].as_str().unwrap().to_string();
    e.ok(&e.a, &["remember", "--text", "<script>alert(1)</script> note", "--source", &eid, "--topic", "<img src=x onerror=alert(1)>"]);
    let out = e.root().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let f = out.join("report.html");
    e.ok(&e.a, &["report", "--out", f.to_str().unwrap(), "--days", "3650"]);
    let html = std::fs::read_to_string(&f).unwrap();
    assert!(html.starts_with("<!doctype html>"));
    assert!(!html.to_lowercase().contains("<script"), "no scripts allowed");
    assert!(!html.contains("<img src=x"), "unescaped input");
    assert!(!html.contains("http://") && !html.contains("https://"), "no external assets");
    assert!(html.contains("Content-Security-Policy"));
    assert!(!html.contains(SENT_B) && !html.contains(SECRET));
    assert!(!html.contains(e.root().to_str().unwrap()), "no absolute paths");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
    // no overwrite without --force; --force replaces
    let (code, _) = e.err(&e.a, &["report", "--out", f.to_str().unwrap()]);
    assert_eq!(code, 6);
    e.ok(&e.a, &["report", "--out", f.to_str().unwrap(), "--force"]);
    // symlink target refused even with --force
    let link = out.join("link.html");
    std::os::unix::fs::symlink(out.join("victim"), &link).unwrap();
    let (code, _) = e.err(&e.a, &["report", "--out", link.to_str().unwrap(), "--force"]);
    assert_ne!(code, 0);
    assert!(!out.join("victim").exists());
    // bad window
    let (code, _) = e.err(&e.a, &["report", "--out", out.join("x.html").to_str().unwrap(), "--days", "0"]);
    assert_eq!(code, 2);
}

fn read_jsonl(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p).unwrap().lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn p2_05_export_bundle_integrity() {
    let e = Env::enrolled();
    let r = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    e.ok(&e.a, &["search", "zzzznone"]);
    e.ok(&e.a, &["feedback", "--trace", r["trace_id"].as_str().unwrap(), "--rating", "useful"]);
    let out = e.root().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let b = out.join("bundle");
    let v = e.ok(&e.a, &["export", "--profile", "improvement", "--out", b.to_str().unwrap(), "--days", "3650"]);
    assert_eq!(v["privacy"]["query_text_included"], false);
    let m: Value = serde_json::from_slice(&std::fs::read(b.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m["schema_version"], "1.0.0");
    assert_eq!(m["privacy"]["raw_content_included"], false);
    assert_eq!(m["privacy"]["paths_included"], false);
    for want in [
        "metrics.json",
        "retrieval_traces.jsonl",
        "cache_usage.json",
        "token_usage.json",
        "memory_inventory.json",
        "system_health.json",
        "config_snapshot.json",
        "evaluation_results.jsonl",
        "feedback.jsonl",
        "changes.jsonl",
        "summary.md",
    ] {
        assert!(b.join(want).is_file(), "missing {want}");
    }
    // every listed file: hash + size + record count match what is on disk
    for f in m["files"].as_array().unwrap() {
        let p = b.join(f["path"].as_str().unwrap());
        let data = std::fs::read(&p).unwrap();
        assert_eq!(blake3::hash(&data).to_hex().to_string(), f["blake3"].as_str().unwrap(), "{}", f["path"]);
        assert_eq!(data.len() as u64, f["bytes"].as_u64().unwrap());
        if let Some(n) = f["records"].as_u64() {
            assert_eq!(read_jsonl(&p).len() as u64, n, "{}", f["path"]);
        }
    }
    // counts reconcile with the store
    let traces = read_jsonl(&b.join("retrieval_traces.jsonl"));
    assert_eq!(traces.len() as i64, e.sqlite_count("a", "SELECT count(*) FROM retrieval_ops"));
    assert!(traces.iter().all(|t| t["query_text"].is_null()));
    assert_eq!(read_jsonl(&b.join("feedback.jsonl")).len() as i64, e.sqlite_count("a", "SELECT count(*) FROM feedback"));
    let metrics: Value = serde_json::from_slice(&std::fs::read(b.join("metrics.json")).unwrap()).unwrap();
    assert_eq!(metrics["schema_version"], 1);
    // no overwrite
    let (code, _) = e.err(&e.a, &["export", "--profile", "improvement", "--out", b.to_str().unwrap()]);
    assert_eq!(code, 6);
    // refuse to write inside the data root or the Claude source dir
    let (code, _) = e.err(&e.a, &["export", "--out", e.data.join("x").to_str().unwrap()]);
    assert_eq!(code, 4);
    let (code, _) = e.err(&e.a, &["export", "--out", e.claude.join("x").to_str().unwrap()]);
    assert_eq!(code, 4);
    // atomic publish: crash or error before rename leaves no output
    let b2 = out.join("bundle2");
    let o = e.cmd(&e.a, &["--json", "export", "--out", b2.to_str().unwrap()]).env("CCMEM_FAILPOINT", "export_before_publish").output().unwrap();
    assert!(!o.status.success());
    assert!(!b2.exists());
    let o = e.cmd(&e.a, &["--json", "export", "--out", b2.to_str().unwrap()]).env("CCMEM_FAILPOINT_ERR", "export_before_publish").output().unwrap();
    assert!(!o.status.success());
    assert!(!b2.exists());
    let left: Vec<_> = std::fs::read_dir(&out).unwrap().flatten().filter(|d| d.file_name().to_string_lossy().starts_with(".ccmem-export-staging")).collect();
    assert!(left.len() <= 1, "error path must clean staging (abort may leave one): {left:?}");
    e.ok(&e.a, &["export", "--out", b2.to_str().unwrap()]);
    // retrieval profile: single JSONL, validated rows
    let rj = out.join("r.jsonl");
    e.ok(&e.a, &["export", "--profile", "retrieval", "--out", rj.to_str().unwrap(), "--days", "3650"]);
    assert_eq!(read_jsonl(&rj).len(), traces.len());
    let (code, _) = e.err(&e.a, &["export", "--profile", "retrieval", "--format", "csv", "--out", out.join("r.csv").to_str().unwrap()]);
    assert_eq!(code, 2);
    let (code, _) = e.err(&e.a, &["export", "--profile", "bogus", "--out", out.join("q").to_str().unwrap()]);
    assert_eq!(code, 2);
    // export is logged
    assert!(e.sqlite_count("a", "SELECT count(*) FROM exports_log") >= 3);
}

fn all_text(dir: &Path) -> String {
    let mut s = String::new();
    if dir.is_file() {
        return std::fs::read_to_string(dir).unwrap();
    }
    for ent in std::fs::read_dir(dir).unwrap().flatten() {
        let p = ent.path();
        if p.is_dir() {
            s.push_str(&all_text(&p));
        } else {
            s.push_str(&std::fs::read_to_string(&p).unwrap());
        }
    }
    s
}

#[test]
fn p2_06_privacy_sentinels_and_query_text_gate() {
    let e = Env::enrolled();
    // secret in a query, a feedback reason, a remembered statement and (fixture) tool output
    let r = e.ok(&e.a, &["search", SECRET]);
    let tid = r["trace_id"].as_str().unwrap().to_string();
    e.ok(&e.a, &["feedback", "--trace", &tid, "--rating", "incorrect", "--reason", &format!("bad {SECRET}"), "--category", "other"]);
    let r2 = e.ok(&e.a, &["search", "AUTH_TIMEOUT_MS"]);
    let eid = hits(&r2)[0]["event_id"].as_str().unwrap().to_string();
    e.ok(&e.a, &["remember", "--text", &format!("remember {SECRET}"), "--source", &eid, "--topic", SECRET]);
    // failing command whose error mentions the secret
    let _ = e.run(&e.a, &["--json", "read", SECRET]);
    let out = e.root().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let b = out.join("bundle");
    e.ok(&e.a, &["export", "--profile", "improvement", "--out", b.to_str().unwrap(), "--days", "3650"]);
    let rj = out.join("r.jsonl");
    e.ok(&e.a, &["export", "--profile", "retrieval", "--out", rj.to_str().unwrap(), "--days", "3650"]);
    let rep = out.join("r.html");
    e.ok(&e.a, &["report", "--out", rep.to_str().unwrap(), "--days", "3650"]);
    let root = e.root().display().to_string();
    for (name, text) in [("bundle", all_text(&b)), ("retrieval", all_text(&rj)), ("report", all_text(&rep))] {
        assert!(!text.contains(SECRET), "{name} leaked the secret");
        assert!(!text.contains("SYNTHETIC-DO-NOT-EXPORT"), "{name} leaked part of the secret");
        assert!(!text.contains(SENT_B), "{name} leaked project B");
        assert!(!text.contains(&root), "{name} leaked an absolute path");
        assert!(!text.contains("project-a"), "{name} leaked the directory name");
    }
    // replay profile requires config + project policy + confirmation
    let rp = out.join("replay");
    let (code, _) = e.err(&e.a, &["export", "--profile", "replay", "--include-query-text", "--out", rp.to_str().unwrap()]);
    assert_eq!(code, 4);
    let (code, _) = e.err(&e.a, &["export", "--profile", "replay", "--out", rp.to_str().unwrap()]);
    assert!(code == 2 || code == 4, "{code}");
    let mut cfg = std::fs::read_to_string(e.data.join("config.toml")).unwrap();
    cfg.push_str("\n[export]\nallow_query_text = true\n");
    std::fs::write(e.data.join("config.toml"), &cfg).unwrap();
    let (code, _) = e.err(&e.a, &["export", "--profile", "replay", "--include-query-text", "--out", rp.to_str().unwrap()]);
    assert_eq!(code, 4, "project policy still denies");
    e.ok(&e.a, &["projects", "policy", "--allow-query-text-export", "true"]);
    assert_eq!(e.sqlite_count("a", "SELECT count(*) FROM change_log WHERE kind='policy'"), 1);
    let (code, _) = e.err(&e.a, &["export", "--profile", "replay", "--include-query-text", "--out", rp.to_str().unwrap()]);
    assert_eq!(code, 10, "confirmation required");
    let dry = e.ok(&e.a, &["export", "--profile", "replay", "--include-query-text", "--dry-run", "--out", rp.to_str().unwrap()]);
    assert!(!rp.exists());
    assert!(dry.to_string().contains("query_text") || dry["privacy"]["query_text_included"] == true, "{dry}");
    e.ok(&e.a, &["export", "--profile", "replay", "--include-query-text", "--yes", "--out", rp.to_str().unwrap()]);
    let m: Value = serde_json::from_slice(&std::fs::read(rp.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m["privacy"]["profile"], "replay_query_text");
    assert_eq!(m["privacy"]["query_text_included"], true);
    // query text was never captured (capture_query_text=false), so even the replay bundle holds none
    let text = all_text(&rp);
    assert!(!text.contains(SECRET), "query text is not captured by default");
    assert!(!text.contains(&root));
}
