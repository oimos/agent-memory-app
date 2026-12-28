//! Shared helpers: clock, IDs, hashing, token estimation, UTF-8 safe truncation,
//! private file/dir creation and path guards.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

pub const ESTIMATION_METHOD: &str = "conservative-chars-v1";
pub const CODE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Current time. Tests may pin the clock with `CCMEM_NOW` (RFC 3339).
pub fn now() -> DateTime<Utc> {
    if let Ok(v) = std::env::var("CCMEM_NOW")
        && let Ok(t) = DateTime::parse_from_rfc3339(&v)
    {
        return t.with_timezone(&Utc);
    }
    Utc::now()
}

pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn now_ts() -> String {
    ts(now())
}

/// Parse `YYYY-MM-DD` (UTC midnight) or RFC 3339.
pub fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Utc));
    }
    let d = NaiveDate::parse_from_str(s, "%Y-%m-%d").with_context(|| format!("invalid date/time '{s}' (use YYYY-MM-DD or RFC 3339)"))?;
    Ok(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).expect("midnight")))
}

/// Normalise any parseable timestamp string to our canonical format.
pub fn normalize_ts(s: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(s).ok().map(|t| ts(t.with_timezone(&Utc)))
}

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

pub fn hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub fn short_hash(bytes: &[u8], n: usize) -> String {
    let h = hash_hex(bytes);
    h[..n.min(h.len())].to_string()
}

/// Keyed hash used for query grouping/aliases. Not anonymisation.
pub fn keyed_hash(key: &[u8; 32], data: &[u8]) -> String {
    blake3::keyed_hash(key, data).to_hex()[..24].to_string()
}

/// 256 random bits as hex (two v4 UUIDs = 244 random bits + version bits; we hash for uniformity).
pub fn random_token() -> String {
    let mut b = Vec::with_capacity(32);
    b.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    b.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    hash_hex(&b)
}

pub fn random_key() -> [u8; 32] {
    let mut b = Vec::with_capacity(32);
    b.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    b.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    *blake3::hash(&b).as_bytes()
}

/// Conservative token estimate: ASCII ~3 chars/token, every non-ASCII char counted as one
/// token. This is an *estimate*, not a Claude tokenizer count.
pub fn estimate_tokens(s: &str) -> u64 {
    let mut ascii = 0u64;
    let mut other = 0u64;
    for c in s.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii.div_ceil(3) + other
}

/// Approximate max chars for a token budget (inverse of estimate for ASCII-heavy text).
pub fn tokens_to_bytes_budget(tokens: u64) -> usize {
    (tokens as usize).saturating_mul(3)
}

/// Truncate to at most `max_bytes` on a char boundary.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Truncate so that the estimated token count is <= max_tokens.
pub fn truncate_tokens(s: &str, max_tokens: u64) -> (&str, bool) {
    if estimate_tokens(s) <= max_tokens {
        return (s, false);
    }
    let mut ascii = 0u64;
    let mut other = 0u64;
    for (i, c) in s.char_indices() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
        if ascii.div_ceil(3) + other > max_tokens {
            return (&s[..i], true);
        }
    }
    (s, false)
}

/// Remove terminal control/escape characters from untrusted text (keeps \n and \t).
pub fn sanitize_text(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\n' || c == '\t' {
                c
            } else if c.is_control() || ('\u{202A}'..='\u{202E}').contains(&c) || ('\u{2066}'..='\u{2069}').contains(&c) {
                ' '
            } else {
                c
            }
        })
        .collect()
}

pub fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in sanitize_text(s).chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            _ => o.push(c),
        }
    }
    o
}

/// Create a directory tree; the leaf (and created parents) get 0700.
pub fn create_private_dir(p: &Path) -> Result<()> {
    if !p.exists() {
        fs::create_dir_all(p).with_context(|| format!("create dir {}", p.display()))?;
    }
    fs::set_permissions(p, fs::Permissions::from_mode(0o700)).with_context(|| format!("chmod 700 {}", p.display()))?;
    Ok(())
}

/// Report if a path is group/world accessible.
pub fn is_permissive(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.permissions().mode() & 0o077 != 0).unwrap_or(false)
}

/// Atomic private write: temp file in the same dir (0600), fsync, rename.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    let mut tmp = tempfile::Builder::new().prefix(".ccmem-tmp-").permissions(fs::Permissions::from_mode(0o600)).tempfile_in(dir).with_context(|| format!("create temp in {}", dir.display()))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error).with_context(|| format!("rename into {}", path.display()))?;
    Ok(())
}

/// Create a new private file, failing if it exists (no symlink follow on create).
pub fn create_new_private(path: &Path) -> Result<fs::File> {
    fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path).with_context(|| format!("create {}", path.display()))
}

/// Lexically absolute path (no filesystem access), resolving `.` and `..`.
pub fn absolutize(p: &Path) -> Result<PathBuf> {
    let base = if p.is_absolute() { PathBuf::new() } else { std::env::current_dir()? };
    let mut out = PathBuf::new();
    for c in base.join(p).components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// Canonicalize the longest existing ancestor and append the remaining (non-existing) parts.
/// Resolves symlinks in existing components so boundary checks compare real locations.
pub fn canonicalize_lenient(p: &Path) -> Result<PathBuf> {
    let abs = absolutize(p)?;
    let mut existing = abs.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(n) => {
                rest.push(n.to_os_string());
                existing.pop();
            }
            None => break,
        }
    }
    let mut c = fs::canonicalize(&existing).unwrap_or(existing);
    for r in rest.into_iter().rev() {
        c.push(r);
    }
    Ok(c)
}

/// Path-component containment (not string prefix).
pub fn path_within(child: &Path, ancestor: &Path) -> bool {
    child.starts_with(ancestor)
}

pub fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).context("HOME is not set")
}

pub fn expand_tilde(s: &str) -> Result<PathBuf> {
    if s == "~" {
        return home_dir();
    }
    if let Some(r) = s.strip_prefix("~/") {
        return Ok(home_dir()?.join(r));
    }
    Ok(PathBuf::from(s))
}

/// POSIX single-quote shell escaping (used only for the generated hook command string).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Process resource usage for the current process (per-invocation measurement).
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct Rusage {
    pub user_cpu_ms: f64,
    pub sys_cpu_ms: f64,
    /// Normalised to bytes (macOS reports bytes, Linux reports KiB).
    pub peak_rss_bytes: i64,
}

pub fn rusage_self() -> Rusage {
    // SAFETY: getrusage writes into a zeroed, properly sized struct.
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) != 0 {
            return Rusage::default();
        }
        let tv = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
        let rss = if cfg!(target_os = "macos") { ru.ru_maxrss } else { ru.ru_maxrss * 1024 };
        Rusage { user_cpu_ms: tv(ru.ru_utime), sys_cpu_ms: tv(ru.ru_stime), peak_rss_bytes: rss }
    }
}

pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Failpoint for crash-consistency tests: `CCMEM_FAILPOINT=<name>` aborts the process.
pub fn failpoint(name: &str) {
    if let Ok(v) = std::env::var("CCMEM_FAILPOINT")
        && v.split(',').any(|x| x == name)
    {
        eprintln!("ccmem: failpoint {name} triggered (test only)");
        std::process::abort();
    }
}

pub fn failpoint_error(name: &str) -> Result<()> {
    if let Ok(v) = std::env::var("CCMEM_FAILPOINT_ERR")
        && v.split(',').any(|x| x == name)
    {
        anyhow::bail!("simulated I/O error at failpoint {name}");
    }
    Ok(())
}

pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (p / 100.0 * (sorted.len() as f64 - 1.0)).round() as usize;
    Some(sorted[rank.min(sorted.len() - 1)])
}

/// `--version` string: package version plus the source digest of the build (see build.rs).
pub const BUILD_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (src ", env!("CCMEM_SOURCE_DIGEST"), ", git ", env!("CCMEM_GIT_REV"), ", ", env!("CCMEM_BUILD_PROFILE"), ")");

/// Implementation identity of this binary (also in doctor and replay manifests).
pub fn build_info() -> serde_json::Value {
    let exe = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)));
    let exe_blake3 = exe.as_ref().and_then(|p| std::fs::read(p).ok()).map(|b| blake3::hash(&b).to_hex()[..16].to_string());
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "source_digest": env!("CCMEM_SOURCE_DIGEST"),
        "source_files": env!("CCMEM_SOURCE_FILES"),
        "git_rev": env!("CCMEM_GIT_REV"),
        "profile": env!("CCMEM_BUILD_PROFILE"),
        "executable": exe.map(|p| p.display().to_string()),
        "executable_blake3": exe_blake3,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_is_utf8_safe() {
        let s = "認証テスト";
        assert_eq!(truncate_utf8(s, 4), "認");
        let (t, cut) = truncate_tokens("abcdef認証", 3);
        assert!(cut);
        assert!(estimate_tokens(t) <= 3);
    }

    #[test]
    fn estimate_counts_non_ascii_conservatively() {
        assert_eq!(estimate_tokens("abc"), 1);
        assert_eq!(estimate_tokens("認証"), 2);
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn sanitize_strips_escapes() {
        assert_eq!(sanitize_text("a\x1b[31mb\u{202E}c"), "a [31mb c");
        assert_eq!(html_escape("<b>&'\""), "&lt;b&gt;&amp;&#39;&quot;");
    }

    #[test]
    fn percentile_works() {
        let v = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(percentile(&v, 50.0), Some(3.0));
        assert_eq!(percentile(&v, 100.0), Some(5.0));
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn shell_quote_escapes() {
        assert_eq!(shell_quote("a b'c"), "'a b'\\''c'");
    }
}
