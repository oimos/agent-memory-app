//! `ccmem dashboard`: optional local, read-only HTTP UI (spec §7.2).
//!
//! - Binds only to a loopback address; refuses anything else.
//! - Per-launch single-use login code (printed once) is exchanged for an HttpOnly,
//!   SameSite=Strict session cookie; the code is invalid after first use or 5 minutes.
//! - Host and Origin are validated (DNS-rebinding mitigation); no CORS; GET/HEAD only.
//! - CSP without inline scripts, no framing, no referrer, nosniff, no-store for API.
//! - Stops on Ctrl+C or after the configured inactivity timeout. No sync/LLM on display.
use crate::aggregates;
use crate::analytics::{self, Window};
use crate::app::Ctx;
use crate::assets;
use crate::error::{Code, code_of};
use crate::registry::{Project, Registry};
use crate::retrieval::{self, Correlation, ReadArgs, SearchArgs};
use crate::util;
use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const COOKIE: &str = "ccmem_session";
const LOGIN_TTL: Duration = Duration::from_secs(300);
const MAX_URI: usize = 2048;

pub struct DashArgs {
    pub port: u16,
    pub no_open: bool,
    pub idle_timeout_secs: Option<u64>,
}

pub struct AppState {
    ctx: Ctx,
    session: String,
    login_code: Mutex<Option<(String, Instant)>>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    started: Instant,
    last_activity: AtomicU64,
    stop: AtomicBool,
    idle: Duration,
}

impl AppState {
    fn touch(&self) {
        self.last_activity.store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn security_headers(h: &mut HeaderMap) {
    h.insert("content-security-policy", HeaderValue::from_static(CSP));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    h.insert("cross-origin-resource-policy", HeaderValue::from_static("same-origin"));
    h.insert("permissions-policy", HeaderValue::from_static("camera=(), microphone=(), geolocation=()"));
}

fn json_resp(status: StatusCode, v: Value) -> Response {
    let mut r = (status, serde_json::to_string(&v).unwrap_or_default()).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn err_resp(status: StatusCode, code: &str, msg: &str) -> Response {
    json_resp(status, json!({"schema_version": 1, "ok": false, "error": {"code": code, "message": msg}}))
}

fn from_err(e: anyhow::Error) -> Response {
    let c = code_of(&e);
    let (st, name) = match c {
        Code::NotFound | Code::NotEnrolled => (StatusCode::NOT_FOUND, "not_found"),
        Code::Usage => (StatusCode::BAD_REQUEST, "usage"),
        Code::PolicyBlocked => (StatusCode::FORBIDDEN, "policy_blocked"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    };
    // Only typed app messages are shown; internal errors (may include paths) are generic.
    let msg = if st == StatusCode::INTERNAL_SERVER_ERROR {
        if std::env::var_os("CCMEM_DEBUG").is_some() {
            eprintln!("ccmem dashboard error: {e:#}");
        }
        "internal error".to_string()
    } else {
        e.to_string()
    };
    err_resp(st, name, &msg)
}

fn ok(v: Value) -> Response {
    json_resp(StatusCode::OK, json!({"schema_version": 1, "ok": true, "data": v}))
}

/// Host/Origin/method/URI/auth gate. Runs for every request.
async fn guard(State(st): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let mut resp = guard_inner(&st, req, next).await;
    security_headers(resp.headers_mut());
    resp
}

async fn guard_inner(st: &Arc<AppState>, req: Request, next: Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    if !st.allowed_hosts.iter().any(|a| a == host) {
        return err_resp(StatusCode::MISDIRECTED_REQUEST, "bad_host", "host not allowed");
    }
    if let Some(o) = req.headers().get(header::ORIGIN) {
        let o = o.to_str().unwrap_or("");
        if !st.allowed_origins.iter().any(|a| a == o) {
            return err_resp(StatusCode::FORBIDDEN, "bad_origin", "origin not allowed");
        }
    }
    if req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("cross-site") {
        return err_resp(StatusCode::FORBIDDEN, "cross_site", "cross-site request refused");
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return err_resp(StatusCode::METHOD_NOT_ALLOWED, "method", "read-only dashboard: GET only");
    }
    if req.uri().to_string().len() > MAX_URI {
        return err_resp(StatusCode::URI_TOO_LONG, "uri_too_long", "request URI too long");
    }
    st.touch();
    if req.uri().path() == "/login" {
        return next.run(req).await;
    }
    let authed = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .any(|(k, v)| k == COOKIE && ct_eq(v, &st.session));
    if !authed {
        if req.uri().path().starts_with("/api/") {
            return err_resp(StatusCode::UNAUTHORIZED, "unauthorized", "open the one-time login URL printed by `ccmem dashboard`");
        }
        let mut r = (StatusCode::UNAUTHORIZED, "CCMEM dashboard: not signed in. Open the one-time login URL printed by `ccmem dashboard` (restart it for a new URL).\n").into_response();
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
        return r;
    }
    next.run(req).await
}

#[derive(Deserialize)]
struct LoginQ {
    code: Option<String>,
}

async fn login(State(st): State<Arc<AppState>>, Query(q): Query<LoginQ>) -> Response {
    let mut g = st.login_code.lock().unwrap();
    let valid = match (&*g, &q.code) {
        (Some((code, at)), Some(given)) => ct_eq(code, given) && at.elapsed() < LOGIN_TTL,
        _ => false,
    };
    if !valid {
        return err_resp(StatusCode::FORBIDDEN, "login_invalid", "login code invalid, expired or already used");
    }
    *g = None; // single use
    let mut r = Response::builder().status(StatusCode::SEE_OTHER).header(header::LOCATION, "/").body(Body::empty()).unwrap();
    let cookie = format!("{COOKIE}={}; HttpOnly; SameSite=Strict; Path=/", st.session);
    r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

async fn static_asset(req: Request) -> Response {
    let path = req.uri().path();
    if path.starts_with("/api/") {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "unknown endpoint");
    }
    // Embedded files only (no filesystem access); unknown paths fall back to the SPA shell.
    let (mime, body) = match assets::get(path) {
        Some(x) => x,
        None if !path.contains('.') => match assets::get("index.html") {
            Some(x) => x,
            None => return (StatusCode::NOT_FOUND, "UI assets not embedded").into_response(),
        },
        None => return err_resp(StatusCode::NOT_FOUND, "not_found", "no such asset"),
    };
    let mut r = Response::new(Body::from(body));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    r
}

fn find_project(ctx: &Ctx, id: &str) -> Result<(Registry, Project)> {
    let reg = Registry::open(ctx, false)?;
    let p = reg.list()?.into_iter().find(|p| p.alias == id && p.state != "removed");
    match p {
        Some(p) => Ok((reg, p)),
        None => crate::bail_code!(Code::NotFound, "unknown project"),
    }
}

#[derive(Deserialize, Default)]
struct Q {
    from: Option<String>,
    to: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
    layer: Option<String>,
    query: Option<String>,
    q: Option<String>,
}

impl Q {
    fn window(&self) -> Result<Window> {
        Window::parse(self.from.as_deref().filter(|s| !s.is_empty()), self.to.as_deref().filter(|s| !s.is_empty()))
    }
    fn limit(&self, ctx: &Ctx) -> usize {
        self.limit.unwrap_or(ctx.config.dashboard.page_size).clamp(1, aggregates::MAX_PAGE)
    }
}

fn human() -> Correlation {
    Correlation { trace_id: None, actor: "human".into(), correlation: "explicit_flag".into(), session_id: None }
}

fn bounded_text(q: Option<&str>) -> Result<Option<String>> {
    match q.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if s.chars().count() > 200 => crate::bail_code!(Code::Usage, "query too long (max 200 chars)"),
        Some(s) => Ok(Some(s.to_string())),
        None => Ok(None),
    }
}

async fn api(State(st): State<Arc<AppState>>, UrlPath(parts): UrlPath<Vec<(String, String)>>, Query(q): Query<Q>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let get = |k: &str| parts.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
    let ctx = &st.ctx;
    let res = (|| -> Result<Value> {
        let (reg, p) = find_project(ctx, &get("id"))?;
        let section = path.split('/').nth(5).unwrap_or("");
        match section {
            "overview" => {
                let db = aggregates::snapshot(&p)?;
                aggregates::overview(&db.conn, &p, &q.window()?)
            }
            "retrieval" => {
                let db = aggregates::snapshot(&p)?;
                aggregates::retrieval(&db.conn, &p, &q.window()?, aggregates::parse_cursor(q.cursor.as_deref())?, q.limit(ctx))
            }
            "traces" => {
                let db = aggregates::snapshot(&p)?;
                aggregates::trace(&db.conn, &get("rest"))?.ok_or_else(|| crate::error::app_err(Code::NotFound, "unknown trace"))
            }
            "memory" => {
                let db = aggregates::snapshot(&p)?;
                let layer = q.layer.clone().unwrap_or_else(|| "L0".into());
                aggregates::memory(&db.conn, &p, &layer, bounded_text(q.query.as_deref())?.as_deref(), aggregates::parse_cursor(q.cursor.as_deref())?, q.limit(ctx))
            }
            "search" => {
                let Some(text) = bounded_text(q.q.as_deref())? else { crate::bail_code!(Code::Usage, "q is required") };
                // Explicit human search: bounded, no pre-retrieval sync, recorded as actor=human.
                let r = retrieval::search(
                    ctx,
                    &reg,
                    &p,
                    SearchArgs {
                        query: text,
                        limit: Some(q.limit.unwrap_or(10).clamp(1, ctx.config.retrieval.max_limit)),
                        max_tokens: None,
                        since: None,
                        until: None,
                        kinds: vec![],
                        topic: None,
                        strategy: None,
                        no_sync: true,
                        include_internal: false,
                        corr: human(),
                    },
                )?;
                Ok(serde_json::to_value(r)?)
            }
            "evidence" => {
                let r = retrieval::read(ctx, &p, ReadArgs { event_id: get("rest"), session_id: None, around: Some(2), max_tokens: None, cursor: q.cursor.clone(), raw: false, corr: human() })?;
                Ok(serde_json::to_value(r)?)
            }
            "usage" => {
                let db = aggregates::snapshot(&p)?;
                analytics::usage_conn(ctx, &db.conn, &p, &q.window()?)
            }
            "health" => {
                let db = aggregates::snapshot(&p)?;
                aggregates::health(ctx, &db.conn, &p, &q.window()?)
            }
            "evaluations" => {
                let db = aggregates::snapshot(&p)?;
                aggregates::evaluations(&db.conn, aggregates::parse_cursor(q.cursor.as_deref())?, q.limit(ctx))
            }
            "experiments" => {
                let db = aggregates::snapshot(&p)?;
                aggregates::experiment(&db.conn, &get("rest"))?.ok_or_else(|| crate::error::app_err(Code::NotFound, "unknown experiment"))
            }
            "exports" => {
                let db = aggregates::snapshot(&p)?;
                aggregates::exports(ctx, &db.conn, &p)
            }
            _ => crate::bail_code!(Code::NotFound, "unknown endpoint"),
        }
    })();
    match res {
        Ok(v) => ok(v),
        Err(e) => from_err(e),
    }
}

async fn projects(State(st): State<Arc<AppState>>) -> Response {
    let r = (|| -> Result<Value> {
        let reg = Registry::open(&st.ctx, false)?;
        Ok(json!(reg.list()?.iter().filter(|p| p.state != "removed").map(aggregates::project_summary).collect::<Vec<_>>()))
    })();
    match r {
        Ok(v) => ok(v),
        Err(e) => from_err(e),
    }
}

async fn meta(State(st): State<Arc<AppState>>) -> Response {
    ok(json!({
        "application_version": env!("CARGO_PKG_VERSION"),
        "ui_assets": assets::KIND,
        "idle_timeout_secs": st.idle.as_secs(),
        "estimation_method": util::ESTIMATION_METHOD,
        "display_timezone": st.ctx.config.budget.timezone,
        "read_only": true,
        "demo": false,
    }))
}

pub fn router_for(ctx: Ctx, port: u16, idle: Duration) -> (Router, Arc<AppState>, String) {
    let login_code = util::random_token();
    let hosts = vec![format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")];
    let origins = hosts.iter().map(|h| format!("http://{h}")).collect();
    let st = Arc::new(AppState {
        ctx,
        session: util::random_token(),
        login_code: Mutex::new(Some((login_code.clone(), Instant::now()))),
        allowed_hosts: hosts,
        allowed_origins: origins,
        started: Instant::now(),
        last_activity: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        idle,
    });
    let app = Router::new()
        .route("/login", get(login))
        .route("/api/v1/meta", get(meta))
        .route("/api/v1/projects", get(projects))
        .route("/api/v1/projects/{id}/{section}", get(api))
        .route("/api/v1/projects/{id}/{section}/{rest}", get(api))
        .fallback(static_asset)
        .layer(middleware::from_fn_with_state(st.clone(), guard))
        .with_state(st.clone());
    (app, st, login_code)
}

pub fn run(ctx: &Ctx, a: &DashArgs) -> Result<Value> {
    let host: IpAddr = ctx.config.dashboard.listen_host.parse().map_err(|_| crate::error::app_err(Code::PolicyBlocked, "dashboard.listen_host must be a loopback IP"))?;
    if !host.is_loopback() {
        crate::bail_code!(Code::PolicyBlocked, "dashboard.listen_host must be loopback (127.0.0.1 or ::1); LAN binding is not supported");
    }
    let idle = Duration::from_secs(a.idle_timeout_secs.unwrap_or(ctx.config.dashboard.idle_timeout_minutes.max(1) * 60).max(1));
    let rt = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build()?;
    let ctx2 = ctx.clone();
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(host, a.port)).await?;
        let port = listener.local_addr()?.port();
        let (app, st, code) = router_for(ctx2, port, idle);
        let host_s = if host.is_ipv6() { format!("[{host}]") } else { host.to_string() };
        let url = format!("http://{host_s}:{port}/login?code={code}");
        {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            if st.ctx.json {
                writeln!(out, "{}", json!({"event": "listening", "url": url, "port": port, "idle_timeout_secs": idle.as_secs(), "ui_assets": assets::KIND}))?;
            } else {
                writeln!(out, "CCMEM dashboard (read-only, loopback only)\n  one-time login URL: {url}\n  stops after {}s idle or on Ctrl+C", idle.as_secs())?;
            }
            out.flush()?;
        }
        if !a.no_open && st.ctx.config.dashboard.open_browser {
            let _ = std::process::Command::new("/usr/bin/open").arg(&url).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
        }
        let st2 = st.clone();
        let reason = Arc::new(Mutex::new("ctrl_c".to_string()));
        let reason2 = reason.clone();
        let shutdown = async move {
            let tick = Duration::from_millis((idle.as_millis() as u64 / 4).clamp(100, 5000));
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => { break; }
                    _ = tokio::time::sleep(tick) => {
                        let last = Duration::from_millis(st2.last_activity.load(Ordering::Relaxed));
                        if st2.started.elapsed().saturating_sub(last) >= idle {
                            *reason2.lock().unwrap() = "idle_timeout".into();
                            break;
                        }
                    }
                }
            }
            st2.stop.store(true, Ordering::Relaxed);
        };
        axum::serve(listener, app).with_graceful_shutdown(shutdown).await?;
        let r = reason.lock().unwrap().clone();
        Ok(json!({"stopped": true, "reason": r}))
    })
}
