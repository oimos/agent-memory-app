//! Incremental, crash-consistent ingestion of Claude Code transcripts into L2 (raw bytes)
//! and L1 (events + FTS) inside one SQLite transaction per batch, together with the
//! source checkpoint. A crash before commit leaves the previous state; after commit the
//! next run resumes at the committed offset.

use crate::app::Ctx;
use crate::error::Code;
use crate::index;
use crate::lock;
use crate::registry::{Project, Registry};
use crate::source::{self, Parsed};
use crate::store::ProjectDb;
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FP_BYTES: u64 = 4096;

#[derive(Debug, Clone)]
pub struct SourceRow {
    pub source_id: String,
    pub session_id: Option<String>,
    pub path: String,
    pub generation: i64,
    pub dev: Option<i64>,
    pub ino: Option<i64>,
    pub committed_offset: i64,
    pub prefix_fp: Option<String>,
    pub tail_fp: Option<String>,
    pub capture_floor: Option<String>,
    pub floor_reached: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct SyncReport {
    pub project_alias: String,
    pub trigger: String,
    pub dry_run: bool,
    pub sources_known: usize,
    pub sources_discovered: usize,
    pub sources_scanned: usize,
    pub records_captured: u64,
    pub bytes_captured: u64,
    pub malformed: u64,
    pub duplicates_skipped: u64,
    pub pre_enrollment_skipped: u64,
    pub partial_tails: u64,
    pub rewrites_detected: u64,
    pub missing_sources: u64,
    pub oversized_gaps: u64,
    pub errors: u64,
    pub error_class: Option<String>,
    pub pending_bytes: u64,
    pub freshness: String,
    pub lock_wait_ms: f64,
    pub wall_ms: f64,
}

pub struct SyncOpts<'a> {
    pub trigger: &'a str,
    pub budget: Option<Duration>,
    pub discover: bool,
    /// Discover new transcripts only in this project's transcript directories (cheap; used by
    /// hook and query-time syncs so a session that has not reached its first Stop hook, or
    /// that ended unexpectedly, is still captured).
    pub scoped_discovery: bool,
    pub dry_run: bool,
}

fn load_sources(db: &ProjectDb) -> Result<Vec<SourceRow>> {
    let mut st = db.conn.prepare("SELECT source_id, session_id, path, generation, dev, ino, committed_offset, prefix_fp, tail_fp, capture_floor, floor_reached FROM sources ORDER BY discovered_at")?;
    let v = st
        .query_map([], |r| {
            Ok(SourceRow {
                source_id: r.get(0)?,
                session_id: r.get(1)?,
                path: r.get(2)?,
                generation: r.get(3)?,
                dev: r.get(4)?,
                ino: r.get(5)?,
                committed_offset: r.get(6)?,
                prefix_fp: r.get(7)?,
                tail_fp: r.get(8)?,
                capture_floor: r.get(9)?,
                floor_reached: r.get::<_, i64>(10)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// Validate that a transcript path is a regular file under a configured Claude root's
/// `projects/` directory (after resolving symlinks). Returns the canonical path.
pub fn validate_source_path(ctx: &Ctx, path: &Path) -> Result<PathBuf> {
    let canon = std::fs::canonicalize(path).with_context(|| "transcript path not accessible".to_string())?;
    let meta = std::fs::metadata(&canon)?;
    if !meta.is_file() {
        crate::bail_code!(Code::PolicyBlocked, "transcript path is not a regular file");
    }
    if canon.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        crate::bail_code!(Code::PolicyBlocked, "transcript path is not a .jsonl file");
    }
    for d in ctx.config.claude_dirs()? {
        if util::path_within(&canon, &d.join("projects")) {
            return Ok(canon);
        }
    }
    crate::bail_code!(Code::PolicyBlocked, "transcript path is outside configured Claude transcript roots")
}

/// Register a source (idempotent by canonical path). Returns source_id.
pub fn register_source(db: &ProjectDb, canon: &Path, session_id: Option<&str>, via: &str) -> Result<(String, bool)> {
    let path_s = canon.display().to_string();
    if let Some(id) = db.conn.query_row("SELECT source_id FROM sources WHERE path=?1", [&path_s], |r| r.get::<_, String>(0)).optional()? {
        return Ok((id, false));
    }
    let id = format!("src-{}", util::short_hash(path_s.as_bytes(), 20));
    let floor = db.project.enrolled_at.clone();
    db.conn.execute(
        "INSERT OR IGNORE INTO sources(source_id, session_id, path, adapter, capture_floor, discovered_at, discovered_via)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![id, session_id, path_s, source::ADAPTER, floor, util::now_ts(), via],
    )?;
    db.conn.execute("INSERT OR IGNORE INTO source_generations(source_id, generation, started_at, reason) VALUES (?1, 1, ?2, 'initial')", params![id, util::now_ts()])?;
    if let Some(sid) = session_id {
        db.conn.execute("INSERT OR IGNORE INTO sessions(session_id, adapter, first_seen) VALUES (?1, ?2, ?3)", params![sid, source::ADAPTER, util::now_ts()])?;
    }
    Ok((id, true))
}

#[derive(Debug, Clone)]
pub struct Discovered {
    pub path: PathBuf,
    pub session_id: Option<String>,
}

/// Bounded discovery of transcripts owned by `project` under configured roots.
/// Ownership: session pin, else header cwd resolved by longest enrolled ancestor.
/// Unknown/ambiguous owners are excluded. In dry-run nothing is written.
pub fn discover(ctx: &Ctx, reg: &Registry, db: &ProjectDb, dry_run: bool) -> Result<Vec<Discovered>> {
    discover_in(ctx, reg, db, dry_run, None)
}

/// Claude Code's transcript directory name for a working directory: every character that is
/// not an ASCII letter or digit becomes '-' (`/Users/a.b/Dev/x_y` -> `-Users-a-b-Dev-x-y`).
pub fn claude_project_dir_name(root: &Path) -> String {
    root.display().to_string().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Transcript directories that can hold this project's sessions: the directory Claude Code
/// derives from the project root under each configured Claude root, plus the directories of
/// already-registered sources. Directories of other projects are never listed.
pub fn project_transcript_dirs(ctx: &Ctx, db: &ProjectDb) -> Result<Vec<PathBuf>> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let roots: Vec<PathBuf> = ctx.config.claude_dirs()?.into_iter().map(|d| d.join("projects")).collect();
    // Compare names with every non-alphanumeric character folded to '-', so the match holds
    // whether or not Claude Code keeps characters such as '_' in the directory name.
    let fold = |n: &str| n.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>();
    let name = claude_project_dir_name(&db.project.root);
    let exact = fold(&name);
    let nested = format!("{exact}-");
    for r in &roots {
        dirs.push(r.join(&name));
        // Sessions started in a subdirectory of the root live in `<name>-<sub...>`. The encoding
        // is lossy (`root-old` is also `<name>-old`), so these are only candidates: ownership is
        // still decided per file by resolve_owner (default deny). Bounded per root.
        if let Ok(rd) = std::fs::read_dir(r) {
            let mut extra: Vec<PathBuf> = rd
                .flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter(|e| e.file_name().to_str().map(fold).is_some_and(|n| n == exact || n.starts_with(&nested)))
                .map(|e| e.path())
                .collect();
            extra.sort();
            extra.truncate(MAX_NESTED_DIRS);
            dirs.extend(extra);
        }
    }
    let mut st = db.conn.prepare("SELECT path FROM sources")?;
    for p in st.query_map([], |r| r.get::<_, String>(0))? {
        let p = PathBuf::from(p?);
        // <root>/projects/<dir>/<sid>.jsonl or <root>/projects/<dir>/<sid>/subagents/<x>.jsonl
        for r in &roots {
            if let Ok(rel) = p.strip_prefix(r)
                && let Some(first) = rel.components().next()
            {
                dirs.push(r.join(first.as_os_str()));
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}

const MAX_NESTED_DIRS: usize = 64;

/// Discovery limited to `only` project directories (None = all directories under the roots).
pub fn discover_in(ctx: &Ctx, reg: &Registry, db: &ProjectDb, dry_run: bool, only: Option<&[PathBuf]>) -> Result<Vec<Discovered>> {
    let mut out = Vec::new();
    let known: std::collections::HashSet<String> = {
        let mut st = db.conn.prepare("SELECT path FROM sources")?;
        st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut budget = ctx.config.sources.discovery_max_files_per_run;
    for cdir in ctx.config.claude_dirs()? {
        let pdir = cdir.join("projects");
        let Ok(rd) = std::fs::read_dir(&pdir) else { continue };
        for ent in rd.flatten() {
            let Ok(ft) = ent.file_type() else { continue };
            if !ft.is_dir() {
                continue; // symlinks and files at this level are ignored
            }
            if let Some(only) = only
                && !only.iter().any(|d| d == &ent.path())
            {
                continue;
            }
            let mut files: Vec<(PathBuf, Option<String>)> = Vec::new();
            if let Ok(rd2) = std::fs::read_dir(ent.path()) {
                for f in rd2.flatten() {
                    let Ok(ft2) = f.file_type() else { continue };
                    let p = f.path();
                    if ft2.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        files.push((p, None));
                    } else if ft2.is_dir() && ctx.config.sources.include_subagents {
                        // <session-id>/subagents/*.jsonl — owned only via the parent's pin.
                        let parent_sid = f.file_name().to_string_lossy().to_string();
                        if let Ok(rd3) = std::fs::read_dir(p.join("subagents")) {
                            for g in rd3.flatten() {
                                let gp = g.path();
                                if g.file_type().map(|t| t.is_file()).unwrap_or(false) && gp.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                                    files.push((gp, Some(parent_sid.clone())));
                                }
                            }
                        }
                    }
                }
            }
            // Parents first, so a subagent can be owned through a pin made in the same run.
            files.sort_by_key(|(_, parent)| parent.is_some());
            for (p, parent) in files {
                let canon = match std::fs::canonicalize(&p) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let ps = canon.display().to_string();
                if known.contains(&ps) {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&canon) else { continue };
                let mtime_ns = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
                let cached: Option<(i64, i64, Option<String>, String)> =
                    reg.conn.query_row("SELECT size, mtime_ns, session_id, owner FROM known_files WHERE path=?1", [&ps], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
                let (sid, owner) = match cached {
                    Some((sz, mt, sid, owner)) if sz == meta.len() as i64 && mt == mtime_ns && !(parent.is_some() && owner == "unowned") => (sid, owner),
                    _ => {
                        if budget == 0 {
                            continue;
                        }
                        budget -= 1;
                        let mut buf = vec![0u8; ctx.config.sources.header_probe_bytes];
                        let n = File::open(&canon).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
                        buf.truncate(n);
                        let (hsid, hcwd, _) = source::probe_header(&buf);
                        let owner = resolve_owner(reg, parent.as_deref().or(hsid.as_deref()), hcwd.as_deref(), parent.is_some(), &ps, dry_run)?;
                        if !dry_run {
                            reg.conn.execute(
                                "INSERT INTO known_files(path, size, mtime_ns, session_id, owner, checked_at) VALUES (?1,?2,?3,?4,?5,?6)
                                 ON CONFLICT(path) DO UPDATE SET size=excluded.size, mtime_ns=excluded.mtime_ns, session_id=excluded.session_id, owner=excluded.owner, checked_at=excluded.checked_at",
                                params![ps, meta.len() as i64, mtime_ns, hsid, owner, util::now_ts()],
                            )?;
                        }
                        (hsid, owner)
                    }
                };
                if owner == db.project.project_id {
                    if !dry_run && let Some(s) = sid.as_deref().or(parent.as_deref()) {
                        reg.pin_session(s, &db.project.project_id, "discovery")?;
                    }
                    out.push(Discovered { path: canon, session_id: sid.or(parent) });
                }
            }
        }
    }
    Ok(out)
}

fn resolve_owner(reg: &Registry, session_id: Option<&str>, cwd: Option<&str>, is_subagent: bool, path: &str, dry_run: bool) -> Result<String> {
    let pinned = match session_id {
        Some(s) => reg.session_pin(s)?,
        None => None,
    };
    if is_subagent {
        // Ownership of subagent transcripts is proven only through the parent session pin.
        return Ok(pinned.unwrap_or_else(|| "unowned".into()));
    }
    let by_cwd = match cwd {
        Some(c) => reg.resolve_path(Path::new(c))?.filter(|p| p.enabled()).map(|p| p.project_id),
        None => None,
    };
    match (pinned, by_cwd) {
        (Some(p), Some(c)) if p != c => {
            if !dry_run {
                reg.quarantine(session_id, Some(path), "conflicting_ownership")?;
            }
            Ok("ambiguous".into())
        }
        (Some(p), _) => Ok(p),
        (None, Some(c)) => Ok(c),
        (None, None) => Ok("unowned".into()),
    }
}

fn fingerprint(f: &mut File, start: u64, len: u64) -> Result<String> {
    let mut buf = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(start))?;
    f.read_exact(&mut buf)?;
    Ok(util::short_hash(&buf, 32))
}

fn fps_for(f: &mut File, committed: u64) -> Result<(Option<String>, Option<String>)> {
    if committed == 0 {
        return Ok((None, None));
    }
    let n = committed.min(FP_BYTES);
    let prefix = fingerprint(f, 0, n)?;
    let tail = fingerprint(f, committed - n, n)?;
    Ok((Some(prefix), Some(tail)))
}

struct Batch {
    records: Vec<(u64, Vec<u8>)>, // (byte_start, bytes incl. terminator)
    end_offset: u64,
}

/// Process one source. Returns whether it is fully caught up.
fn ingest_source(ctx: &Ctx, db: &mut ProjectDb, src: &SourceRow, deadline: Option<Instant>, rep: &mut SyncReport) -> Result<bool> {
    let path = Path::new(&src.path);
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path);
    let mut f = match file {
        Ok(f) => f,
        Err(_) => {
            rep.missing_sources += 1;
            db.conn.execute("UPDATE sources SET coverage_state='source_missing', last_sync=?2 WHERE source_id=?1", params![src.source_id, util::now_ts()])?;
            return Ok(true);
        }
    };
    let meta = f.metadata()?;
    let size = meta.len();
    let (dev, ino) = (meta.dev() as i64, meta.ino() as i64);
    let mut generation = src.generation;
    let mut committed = src.committed_offset as u64;
    let mut floor_reached = src.floor_reached;

    // Identity / rewrite detection (never relies on mtime alone).
    let identity_changed = src.dev.is_some() && (src.dev != Some(dev) || src.ino != Some(ino));
    let mut rewritten = size < committed;
    if !rewritten && committed > 0 {
        let (p, t) = fps_for(&mut f, committed)?;
        if p != src.prefix_fp || t != src.tail_fp {
            rewritten = true;
        }
    }
    if rewritten {
        rep.rewrites_detected += 1;
        let reason = if size < committed { "truncated_or_replaced" } else { "content_changed" };
        let tx = db.conn.transaction()?;
        generation += 1;
        tx.execute(
            "INSERT INTO source_generations(source_id, generation, started_at, reason, prev_committed_offset) VALUES (?1,?2,?3,?4,?5)",
            params![src.source_id, generation, util::now_ts(), reason, committed as i64],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO source_gaps(source_id, generation, byte_start, byte_end, kind, detail, detected_at) VALUES (?1,?2,0,NULL,'divergence',?3,?4)",
            params![src.source_id, generation - 1, reason, util::now_ts()],
        )?;
        tx.execute(
            "UPDATE sources SET generation=?2, committed_offset=0, prefix_fp=NULL, tail_fp=NULL, floor_reached=0, coverage_state='rewritten' WHERE source_id=?1",
            params![src.source_id, generation],
        )?;
        tx.commit()?;
        committed = 0;
        floor_reached = false;
    } else if identity_changed {
        // Same content prefix under a new inode (e.g. atomic replace that preserved content).
        db.conn.execute("UPDATE sources SET dev=?2, ino=?3 WHERE source_id=?1", params![src.source_id, dev, ino])?;
    }

    let floor = src.capture_floor.clone().unwrap_or_else(|| db.project.enrolled_at.clone());
    let max_rec = ctx.config.storage.max_record_bytes;
    let chunk = ctx.config.collector.chunk_bytes.max(4096);
    let batch_max = ctx.config.collector.batch_records.max(1);
    f.seek(SeekFrom::Start(committed))?;
    let mut pos = committed; // absolute offset of start of `buf`
    let mut buf: Vec<u8> = Vec::with_capacity(chunk);
    let mut batch = Batch { records: Vec::new(), end_offset: committed };
    let mut discarding_oversized: Option<u64> = None;
    let mut read_buf = vec![0u8; chunk];
    let mut caught_up = true;
    loop {
        let n = f.read(&mut read_buf)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&read_buf[..n]);
        let mut consumed = 0usize;
        while let Some(nl) = memchr(&buf[consumed..]) {
            let end = consumed + nl + 1;
            let start_abs = pos + consumed as u64;
            if let Some(gs) = discarding_oversized.take() {
                record_gap(&db.conn, &src.source_id, generation, gs, pos + end as u64, "oversized", "record exceeded max_record_bytes; bytes not retained")?;
                rep.oversized_gaps += 1;
            } else {
                batch.records.push((start_abs, buf[consumed..end].to_vec()));
            }
            batch.end_offset = pos + end as u64;
            consumed = end;
            if batch.records.len() >= batch_max {
                commit_batch(db, src, generation, &floor, &mut floor_reached, &mut batch, dev, ino, &mut f, rep)?;
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    caught_up = false;
                    break;
                }
            }
        }
        if !caught_up {
            break;
        }
        buf.drain(..consumed);
        pos += consumed as u64;
        if discarding_oversized.is_some() {
            pos += buf.len() as u64;
            buf.clear();
        } else if buf.len() > max_rec {
            discarding_oversized = Some(pos);
            pos += buf.len() as u64;
            buf.clear();
        }
    }
    if !batch.records.is_empty() || batch.end_offset > committed {
        commit_batch(db, src, generation, &floor, &mut floor_reached, &mut batch, dev, ino, &mut f, rep)?;
    }
    let committed_now: i64 = db.conn.query_row("SELECT committed_offset FROM sources WHERE source_id=?1", [&src.source_id], |r| r.get(0))?;
    let tail = size.saturating_sub(committed_now as u64);
    let state = if !caught_up {
        "pending"
    } else if tail > 0 {
        rep.partial_tails += 1;
        "partial_tail"
    } else {
        "current"
    };
    if !caught_up {
        rep.pending_bytes += tail;
    }
    db.conn.execute(
        "UPDATE sources SET coverage_state=?2, partial_tail_bytes=?3, observed_size=?4, last_sync=?5, dev=?6, ino=?7, last_error=NULL WHERE source_id=?1",
        params![src.source_id, state, if caught_up { tail as i64 } else { 0 }, size as i64, util::now_ts(), dev, ino],
    )?;
    Ok(caught_up)
}

fn memchr(b: &[u8]) -> Option<usize> {
    b.iter().position(|c| *c == b'\n')
}

fn record_gap(conn: &rusqlite::Connection, source_id: &str, generation: i64, start: u64, end: u64, kind: &str, detail: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO source_gaps(source_id, generation, byte_start, byte_end, kind, detail, detected_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![source_id, generation, start as i64, end as i64, kind, detail, util::now_ts()],
    )?;
    Ok(())
}

/// Extend a contiguous pre-enrollment gap or start a new one (inside the batch tx).
fn note_pre_enrollment(tx: &Transaction, source_id: &str, generation: i64, start: u64, end: u64) -> Result<()> {
    let n = tx.execute(
        "UPDATE source_gaps SET byte_end=?4 WHERE source_id=?1 AND generation=?2 AND kind='pre_enrollment' AND byte_end=?3 AND resolved=0",
        params![source_id, generation, start as i64, end as i64],
    )?;
    if n == 0 {
        tx.execute(
            "INSERT OR IGNORE INTO source_gaps(source_id, generation, byte_start, byte_end, kind, detail, detected_at) VALUES (?1,?2,?3,?4,'pre_enrollment','records before capture floor were not captured; use `ccmem import`',?5)",
            params![source_id, generation, start as i64, end as i64, util::now_ts()],
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn commit_batch(db: &mut ProjectDb, src: &SourceRow, generation: i64, floor: &str, floor_reached: &mut bool, batch: &mut Batch, dev: i64, ino: i64, f: &mut File, rep: &mut SyncReport) -> Result<()> {
    let root = db.project.root.clone();
    let cfg_chunk;
    let cfg_max_idx;
    {
        // Pull limits from the stored project context (set by caller via thread-local ctx).
        cfg_chunk = CHUNK_CHARS.with(|c| *c.borrow());
        cfg_max_idx = MAX_IDX.with(|c| *c.borrow());
    }
    let tx = db.conn.transaction()?;
    let mut fr = *floor_reached;
    // Records without a timestamp cannot be placed relative to the floor on their own. Claude
    // Code writes such metadata lines (`last-prompt`, `mode`, `permission-mode`,
    // `api-request-route`) before the first message of every session, so before the floor:
    // - a ts-less line that carries conversational text (e.g. a `summary` line, which can
    //   summarize pre-enrollment turns of a resumed session) is never captured;
    // - a pure metadata line (no text) waits for the next timestamped record: at or after the
    //   floor -> captured with it; before -> pre-enrollment gap.
    // Metadata lines still undecided at the end of the batch are carried over (the checkpoint
    // stops before them) up to HOLD_MAX_*; beyond that they become a pre-enrollment gap.
    let mut undecided: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut work: Vec<(u64, Vec<u8>, bool)> = Vec::new();
    for (start, bytes) in batch.records.drain(..) {
        if fr {
            work.push((start, bytes, true));
            continue;
        }
        let parsed = std::str::from_utf8(bytes.strip_suffix(b"\n").unwrap_or(&bytes)).ok().and_then(|t| source::parse_line(t.trim_end_matches('\r')));
        match parsed.as_ref().and_then(|p| p.ts.clone()) {
            None if parsed.as_ref().is_some_and(|p| p.text.trim().is_empty()) => undecided.push((start, bytes)),
            None => {
                work.extend(undecided.drain(..).map(|(s, b)| (s, b, false)));
                work.push((start, bytes, false));
            }
            Some(t) if t.as_str() >= floor => {
                fr = true;
                work.extend(undecided.drain(..).map(|(s, b)| (s, b, true)));
                work.push((start, bytes, true));
            }
            Some(_) => {
                work.extend(undecided.drain(..).map(|(s, b)| (s, b, false)));
                work.push((start, bytes, false));
            }
        }
    }
    let held_bytes: usize = undecided.iter().map(|(_, b)| b.len()).sum();
    let hold = !undecided.is_empty() && undecided.len() <= HOLD_MAX_RECORDS && held_bytes <= HOLD_MAX_BYTES;
    let checkpoint = if hold { undecided[0].0 } else { batch.end_offset };
    if !hold {
        work.extend(undecided.drain(..).map(|(s, b)| (s, b, false)));
    }
    for (start, bytes, capture) in work {
        let end = start + bytes.len() as u64;
        if !capture {
            rep.pre_enrollment_skipped += 1;
            note_pre_enrollment(&tx, &src.source_id, generation, start, end)?;
            continue;
        }
        let (content, line_ending) = if bytes.ends_with(b"\r\n") { (&bytes[..bytes.len() - 2], "crlf") } else { (&bytes[..bytes.len() - 1], "lf") };
        let text = std::str::from_utf8(content).ok();
        let parsed: Option<Parsed> = text.and_then(source::parse_line);
        let ingest = ingest_record(&tx, src, generation, start, end, &bytes, line_ending, text, parsed.as_ref(), &root, cfg_chunk, cfg_max_idx)?;
        match ingest {
            Ingested::New { malformed } => {
                rep.records_captured += 1;
                rep.bytes_captured += bytes.len() as u64;
                if malformed {
                    rep.malformed += 1;
                }
            }
            Ingested::Duplicate => rep.duplicates_skipped += 1,
        }
    }
    // Verify the source did not change underneath us before committing the checkpoint.
    let m = f.metadata()?;
    if m.ino() as i64 != ino || m.len() < batch.end_offset {
        drop(tx);
        crate::bail_code!(Code::Integrity, "source changed during read; will retry on next sync");
    }
    let (pfp, tfp) = fps_for(f, checkpoint)?;
    tx.execute(
        "UPDATE sources SET committed_offset=?2, prefix_fp=?3, tail_fp=?4, dev=?5, ino=?6, floor_reached=?7, generation=?8 WHERE source_id=?1",
        params![src.source_id, checkpoint as i64, pfp, tfp, dev, ino, fr as i64, generation],
    )?;
    util::failpoint("before_commit");
    util::failpoint_error("before_commit")?;
    tx.commit()?;
    util::failpoint("after_commit");
    *floor_reached = fr;
    // Carried-over metadata lines lead the next batch of this pass (or the next sync).
    batch.records = undecided;
    Ok(())
}

/// Upper bounds for ts-less metadata lines carried over while waiting for a timestamp.
const HOLD_MAX_RECORDS: usize = 32;
const HOLD_MAX_BYTES: usize = 64 * 1024;

thread_local! {
    static CHUNK_CHARS: std::cell::RefCell<usize> = const { std::cell::RefCell::new(2000) };
    static MAX_IDX: std::cell::RefCell<usize> = const { std::cell::RefCell::new(400_000) };
}

enum Ingested {
    New { malformed: bool },
    Duplicate,
}

pub fn record_id_for(source_id: &str, generation: i64, start: u64) -> String {
    format!("rec-{}", util::short_hash(format!("{source_id}|{generation}|{start}").as_bytes(), 20))
}

pub fn event_id_for(record_id: &str) -> String {
    format!("evt-{}", util::short_hash(record_id.as_bytes(), 20))
}

#[allow(clippy::too_many_arguments)]
fn ingest_record(
    tx: &Transaction,
    src: &SourceRow,
    generation: i64,
    start: u64,
    end: u64,
    bytes: &[u8],
    line_ending: &str,
    text: Option<&str>,
    parsed: Option<&Parsed>,
    root: &Path,
    chunk_chars: usize,
    max_idx: usize,
) -> Result<Ingested> {
    let record_id = record_id_for(&src.source_id, generation, start);
    let parse_state = match (text, parsed) {
        (None, _) => "invalid_utf8",
        (Some(_), None) => "malformed",
        (Some(_), Some(p)) if !p.known_type => "unknown_type",
        _ => "parsed",
    };
    let hash = util::hash_hex(bytes);
    let n = tx.execute(
        "INSERT OR IGNORE INTO raw_records(record_id, source_id, generation, byte_start, byte_end, raw_bytes, hash, line_ending, parse_state, record_ts, captured_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![record_id, src.source_id, generation, start as i64, end as i64, bytes, hash, line_ending, parse_state, parsed.and_then(|p| p.ts.clone()), util::now_ts()],
    )?;
    if n == 0 {
        return Ok(Ingested::Duplicate);
    }
    let Some(p) = parsed else {
        return Ok(Ingested::New { malformed: parse_state != "parsed" && parse_state != "unknown_type" });
    };
    let event_id = event_id_for(&record_id);
    let session_id = src.session_id.clone().or_else(|| p.session_id.clone());
    let mut flags: Vec<&str> = Vec::new();
    if p.is_sidechain {
        flags.push("sidechain");
    }
    if let Some(c) = &p.cwd {
        let cp = util::absolutize(Path::new(c)).unwrap_or_default();
        if !util::path_within(&cp, root) {
            flags.push("cwd_outside_project_root");
        }
    }
    if let (Some(a), Some(b)) = (&src.session_id, &p.session_id)
        && a != b
    {
        flags.push("session_id_mismatch");
    }
    if !p.known_type {
        flags.push("unsupported_record_type");
    }
    // Internal ccmem retrieval activity is retained but excluded from ordinary ranking.
    let mut internal = p.tool_uses.iter().any(|t| t.2);
    for rid in &p.tool_result_ids {
        let is_cc: Option<i64> = tx.query_row("SELECT is_ccmem FROM tool_uses WHERE tool_use_id=?1", [rid], |r| r.get(0)).optional()?;
        if is_cc == Some(1) {
            internal = true;
        }
    }
    if internal {
        flags.push("ccmem_internal");
    }
    let full_chars = p.text.chars().count();
    let (stored_text, truncated) = if full_chars > max_idx { (p.text.chars().take(max_idx).collect::<String>(), true) } else { (p.text.clone(), false) };
    if truncated {
        flags.push("projection_truncated");
    }
    tx.execute(
        "INSERT INTO events(event_id, raw_record_id, session_id, source_id, seq, ts, role, kind, text, text_chars, text_truncated, tool_name, model, record_uuid, parent_uuid, flags, content_hash, internal)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
        params![
            event_id, record_id, session_id, src.source_id, start as i64, p.ts, p.role, p.kind, stored_text,
            full_chars as i64, truncated as i64, p.tool_name, p.model, p.uuid, p.parent_uuid,
            serde_json::to_string(&flags)?, util::short_hash(stored_text.as_bytes(), 32), internal as i64
        ],
    )?;
    for (id, name, is_cc) in &p.tool_uses {
        tx.execute("INSERT OR IGNORE INTO tool_uses(tool_use_id, event_id, tool_name, is_ccmem) VALUES (?1,?2,?3,?4)", params![id, event_id, name, *is_cc as i64])?;
    }
    index::index_event(tx, &event_id, &p.kind, p.ts.as_deref(), &stored_text, internal, chunk_chars)?;
    if let Some(u) = &p.usage {
        let (key, conf) = match &p.usage_key {
            Some(k) => (k.clone(), "message_id_request_id"),
            None => (record_id.clone(), "none_record_level"),
        };
        tx.execute(
            "INSERT OR IGNORE INTO usage_observations(obs_id, source, event_id, session_id, provider, model, request_key, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, estimated, raw_schema, dedup_confidence, ts)
             VALUES (?1,'transcript',?2,?3,'claude_code',?4,?5,?6,?7,?8,?9,0,'anthropic-message-usage-v1',?10,?11)",
            params![util::new_id("use"), event_id, session_id, p.model, key, u.input, u.output, u.cache_read, u.cache_write, conf, p.ts],
        )?;
    }
    if let Some(sid) = &session_id {
        tx.execute(
            "INSERT INTO sessions(session_id, adapter, first_seen, last_activity, started_at, model) VALUES (?1,?2,?3,?4,?4,?5)
             ON CONFLICT(session_id) DO UPDATE SET last_activity=max(coalesce(sessions.last_activity,''), coalesce(excluded.last_activity,'')),
               started_at=coalesce(sessions.started_at, excluded.started_at), model=coalesce(excluded.model, sessions.model)",
            params![sid, source::ADAPTER, util::now_ts(), p.ts, p.model],
        )?;
    }
    Ok(Ingested::New { malformed: false })
}

/// Re-derive the "internal CCMEM activity" classification of captured events from their L2
/// raw records with the current detector (tool_uses.is_ccmem, events.internal, the
/// `ccmem_internal` flag). Used by `ccmem rebuild` before the L1 projection is regenerated, so
/// events captured by an older, narrower detector stop outranking historical evidence.
/// Raw records are only read. Returns the number of events whose classification changed.
pub fn reclassify_ccmem_internal(conn: &rusqlite::Connection) -> Result<usize> {
    use crate::index::REBUILD_BATCH;
    let parse = |raw: &[u8]| {
        let c = raw.strip_suffix(b"\n").unwrap_or(raw);
        let c = c.strip_suffix(b"\r").unwrap_or(c);
        std::str::from_utf8(c).ok().and_then(source::parse_line)
    };
    // Pass 1: tool_uses.is_ccmem from the raw tool_use records. Pass 2: events.internal for
    // tool records and for events currently marked internal. Both stream in id-keyed batches
    // so memory stays bounded by REBUILD_BATCH records.
    let mut p1 = conn.prepare(
        "SELECT e.id, r.raw_bytes FROM events e JOIN raw_records r ON r.record_id = e.raw_record_id
         WHERE e.id > ?1 AND e.kind = 'tool_use' ORDER BY e.id LIMIT ?2",
    )?;
    let mut last = 0i64;
    loop {
        let batch: Vec<(i64, Vec<u8>)> = p1.query_map(params![last, REBUILD_BATCH], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        let Some(l) = batch.last() else { break };
        last = l.0;
        for (_, raw) in &batch {
            for (tid, _, is_cc) in parse(raw).map(|p| p.tool_uses).unwrap_or_default() {
                conn.execute("UPDATE tool_uses SET is_ccmem=?2 WHERE tool_use_id=?1", params![tid, is_cc as i64])?;
            }
        }
    }
    let mut p2 = conn.prepare(
        "SELECT e.id, e.event_id, r.raw_bytes, e.internal, e.flags FROM events e JOIN raw_records r ON r.record_id = e.raw_record_id
         WHERE e.id > ?1 AND (e.kind IN ('tool_use', 'tool_result', 'tool_error') OR e.internal = 1) ORDER BY e.id LIMIT ?2",
    )?;
    let mut changed = 0;
    last = 0;
    loop {
        let batch: Vec<(i64, String, Vec<u8>, i64, String)> =
            p2.query_map(params![last, REBUILD_BATCH], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
        let Some(l) = batch.last() else { break };
        last = l.0;
        for (_, id, raw, was, flags) in &batch {
            let Some(p) = parse(raw) else { continue };
            let mut internal = p.tool_uses.iter().any(|t| t.2);
            for rid in &p.tool_result_ids {
                let is_cc: Option<i64> = conn.query_row("SELECT is_ccmem FROM tool_uses WHERE tool_use_id=?1", [rid], |r| r.get(0)).optional()?;
                internal |= is_cc == Some(1);
            }
            if internal == (*was != 0) {
                continue;
            }
            let mut f: Vec<String> = serde_json::from_str(flags).unwrap_or_default();
            f.retain(|x| x != "ccmem_internal");
            if internal {
                f.push("ccmem_internal".into());
            }
            conn.execute("UPDATE events SET internal=?2, flags=?3 WHERE event_id=?1", params![id, internal as i64, serde_json::to_string(&f)?])?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Consume hook dirty markers: register their transcript paths as sources.
fn consume_dirty(ctx: &Ctx, reg: &Registry, db: &ProjectDb, dry_run: bool) -> Result<Vec<PathBuf>> {
    let dir = db.dirty_dir();
    let mut consumed = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(consumed) };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if !dry_run
            && let Some(tp) = v.get("transcript_path").and_then(|x| x.as_str())
            && let Ok(canon) = validate_source_path(ctx, Path::new(tp))
        {
            let sid = v.get("session_id").and_then(|x| x.as_str());
            if sid.is_none_or(|s| reg.session_pin(s).ok().flatten().as_deref() == Some(&db.project.project_id)) {
                register_source(db, &canon, sid, "hook")?;
            }
        }
        consumed.push(p);
    }
    Ok(consumed)
}

/// Common idempotent collector entry point (hooks, scheduler, search, CLI).
pub fn sync_project(ctx: &Ctx, reg: &Registry, project: &Project, opts: &SyncOpts) -> Result<SyncReport> {
    sync_project_inner(ctx, reg, project, opts, false)
}

/// `lock_held`: the caller already owns `sync.lock` (flock is per open file description, so
/// re-acquiring it from the same process would block until the wait timeout).
fn sync_project_inner(ctx: &Ctx, reg: &Registry, project: &Project, opts: &SyncOpts, lock_held: bool) -> Result<SyncReport> {
    let started = Instant::now();
    let started_ts = util::now_ts();
    let deadline = opts.budget.map(|b| started + b);
    let mut rep = SyncReport { project_alias: project.alias.clone(), trigger: opts.trigger.into(), dry_run: opts.dry_run, freshness: "current_for_known_sources".into(), ..Default::default() };
    if !project.enabled() {
        rep.freshness = "project_disabled".into();
        return Ok(rep);
    }
    CHUNK_CHARS.with(|c| *c.borrow_mut() = ctx.config.storage.chunk_chars.max(200));
    MAX_IDX.with(|c| *c.borrow_mut() = ctx.config.storage.max_indexed_chars_per_event.max(1000));

    if opts.dry_run {
        let db = ProjectDb::open_read_only(project)?;
        let srcs = load_sources(&db)?;
        rep.sources_known = srcs.len();
        for s in &srcs {
            if let Ok(m) = std::fs::metadata(&s.path) {
                rep.pending_bytes += m.len().saturating_sub(s.committed_offset as u64);
            } else {
                rep.missing_sources += 1;
            }
        }
        if opts.discover {
            let d = discover(ctx, reg, &db, true)?;
            rep.sources_discovered = d.len();
            for x in &d {
                rep.pending_bytes += std::fs::metadata(&x.path).map(|m| m.len()).unwrap_or(0);
            }
        }
        rep.freshness = "dry_run".into();
        return Ok(rep);
    }

    let lock_wait = opts.budget.map(|b| b / 2).unwrap_or(Duration::from_secs(30));
    let lw_start = Instant::now();
    let _lock = if lock_held {
        None
    } else {
        let Some(l) = lock::try_lock(&project.store.join("sync.lock"), lock_wait)? else {
            rep.freshness = "partial_sync_in_progress".into();
            rep.lock_wait_ms = lw_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(rep);
        };
        Some(l)
    };
    rep.lock_wait_ms = lw_start.elapsed().as_secs_f64() * 1000.0;
    let busy = opts.budget.map(|b| b.as_millis() as u64).unwrap_or(5000).max(50);
    let mut db = ProjectDb::open(project, busy)?;
    let markers = consume_dirty(ctx, reg, &db, false)?;
    if opts.discover || opts.scoped_discovery {
        let scope = if opts.discover { None } else { Some(project_transcript_dirs(ctx, &db)?) };
        let found = discover_in(ctx, reg, &db, false, scope.as_deref())?;
        rep.sources_discovered = found.len();
        for d in found {
            register_source(&db, &d.path, d.session_id.as_deref(), if opts.discover { "discovery" } else { "scoped_discovery" })?;
        }
    }
    let srcs = load_sources(&db)?;
    rep.sources_known = srcs.len();
    let mut all_caught_up = true;
    for s in &srcs {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            all_caught_up = false;
            if let Ok(m) = std::fs::metadata(&s.path) {
                rep.pending_bytes += m.len().saturating_sub(s.committed_offset as u64);
            }
            continue;
        }
        rep.sources_scanned += 1;
        match ingest_source(ctx, &mut db, s, deadline, &mut rep) {
            Ok(done) => all_caught_up &= done,
            Err(e) => {
                rep.errors += 1;
                rep.error_class = Some(classify_error(&e));
                all_caught_up = false;
                db.conn.execute("UPDATE sources SET last_error=?2, coverage_state='error' WHERE source_id=?1", params![s.source_id, rep.error_class])?;
            }
        }
    }
    if all_caught_up {
        for m in markers {
            let _ = std::fs::remove_file(m);
        }
    }
    rep.freshness = if rep.errors > 0 {
        "partial_errors".into()
    } else if !all_caught_up {
        "partial_time_budget".into()
    } else {
        "current_for_known_sources".into()
    };
    rep.wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    let ru = util::rusage_self();
    db.conn.execute(
        "INSERT INTO sync_runs(run_id, trigger, started_at, ended_at, sources_scanned, records_captured, bytes_captured, malformed, duplicates_skipped, pre_enrollment_skipped, partial_tails, rewrites_detected, missing_sources, errors, error_class, freshness, wall_ms, user_cpu_ms, sys_cpu_ms, peak_rss_bytes, lock_wait_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
        params![
            util::new_id("sync"), opts.trigger, started_ts, util::now_ts(), rep.sources_scanned as i64,
            rep.records_captured as i64, rep.bytes_captured as i64, rep.malformed as i64, rep.duplicates_skipped as i64,
            rep.pre_enrollment_skipped as i64, rep.partial_tails as i64, rep.rewrites_detected as i64, rep.missing_sources as i64,
            rep.errors as i64, rep.error_class, rep.freshness, rep.wall_ms, ru.user_cpu_ms, ru.sys_cpu_ms, ru.peak_rss_bytes, rep.lock_wait_ms
        ],
    )?;
    Ok(rep)
}

pub fn classify_error(e: &anyhow::Error) -> String {
    let s = format!("{e:#}").to_lowercase();
    if s.contains("disk") || s.contains("full") {
        "disk_full".into()
    } else if s.contains("permission") {
        "permission_denied".into()
    } else if s.contains("changed during read") {
        "source_changed_during_read".into()
    } else if s.contains("corrupt") || s.contains("malformed database") {
        "db_corrupt".into()
    } else if s.contains("locked") || s.contains("busy") {
        "db_busy".into()
    } else if s.contains("simulated") {
        "simulated_io_error".into()
    } else {
        "io_error".into()
    }
}

#[derive(Debug, Serialize)]
pub struct ImportPreview {
    pub since: String,
    pub sources: usize,
    pub candidate_records: u64,
    pub candidate_bytes: u64,
    pub applied: bool,
    pub captured_records: u64,
}

/// Explicit backfill: lower the capture floor and capture previously skipped
/// pre-enrollment ranges (and newly discovered historical sources).
pub fn import(ctx: &Ctx, reg: &Registry, project: &Project, since: &str, apply: bool) -> Result<ImportPreview> {
    if !project.enabled() {
        crate::bail_code!(Code::PolicyBlocked, "project is disabled");
    }
    let since_norm = if since == "all" {
        "0000-01-01T00:00:00.000Z".to_string()
    } else {
        util::ts(util::parse_time(since).map_err(|_| crate::error::app_err(Code::Usage, "--since must be an RFC 3339 timestamp or YYYY-MM-DD"))?)
    };
    let since = since_norm.as_str();
    let mut prev = ImportPreview { since: since.into(), sources: 0, candidate_records: 0, candidate_bytes: 0, applied: false, captured_records: 0 };
    let db_ro = ProjectDb::open_read_only(project)?;
    let mut paths: Vec<(PathBuf, Option<String>, u64)> = Vec::new();
    let mut floors: Vec<String> = Vec::new();
    for s in load_sources(&db_ro)? {
        // Rescan from 0: duplicates are ignored by the (source, generation, offset) key.
        paths.push((PathBuf::from(&s.path), s.session_id.clone(), 0));
        floors.push(s.capture_floor.clone().unwrap_or_else(|| project.enrolled_at.clone()));
    }
    for d in discover(ctx, reg, &db_ro, true)? {
        paths.push((d.path, d.session_id, 0));
        floors.push(project.enrolled_at.clone());
    }
    drop(db_ro);
    for (i, (p, _, _)) in paths.iter().enumerate() {
        let floor = floors[i].as_str();
        let Ok(bytes) = std::fs::read(p) else { continue };
        prev.sources += 1;
        // Mirror the capture rule: once a timestamp >= since is seen, untimestamped lines
        // follow it; lines already past the current floor were captured before.
        let mut reached = false;
        let mut below_floor = true;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if !line.ends_with(b"\n") {
                continue;
            }
            let ts = std::str::from_utf8(line).ok().and_then(|t| source::parse_line(t.trim_end())).and_then(|p| p.ts);
            if let Some(t) = &ts {
                reached |= t.as_str() >= since;
                below_floor = t.as_str() < floor;
            }
            let ok = reached && below_floor;
            if ok {
                prev.candidate_records += 1;
                prev.candidate_bytes += line.len() as u64;
            }
        }
    }
    if !apply {
        return Ok(prev);
    }
    let _lock = lock::try_lock(&project.store.join("sync.lock"), Duration::from_secs(30))?.context("sync lock busy")?;
    let mut db = ProjectDb::open(project, 5000)?;
    for d in discover(ctx, reg, &db, false)? {
        register_source(&db, &d.path, d.session_id.as_deref(), "import")?;
    }
    db.conn.execute("UPDATE sources SET capture_floor=?1 WHERE capture_floor IS NULL OR capture_floor > ?1", [since])?;
    CHUNK_CHARS.with(|c| *c.borrow_mut() = ctx.config.storage.chunk_chars.max(200));
    MAX_IDX.with(|c| *c.borrow_mut() = ctx.config.storage.max_indexed_chars_per_event.max(1000));
    let mut rep = SyncReport::default();
    for s in load_sources(&db)? {
        // Re-read the already-committed region of the current generation from 0 so that
        // records skipped before the old floor are captured; the checkpoint is preserved.
        let mut src = s.clone();
        let committed = src.committed_offset;
        src.committed_offset = 0;
        src.floor_reached = false;
        src.capture_floor = Some(since.to_string());
        let Ok(mut f) = File::open(&src.path) else { continue };
        let meta = f.metadata()?;
        let mut data = vec![0u8; committed as usize];
        if committed > 0 {
            f.read_exact(&mut data)?;
        }
        let mut batch = Batch { records: Vec::new(), end_offset: committed as u64 };
        let mut off = 0u64;
        for line in data.split_inclusive(|b| *b == b'\n') {
            batch.records.push((off, line.to_vec()));
            off += line.len() as u64;
        }
        let mut fr = false;
        let before = rep.records_captured;
        // Commit restored region (checkpoint stays at `committed`).
        commit_batch(&mut db, &src, s.generation, since, &mut fr, &mut batch, meta.dev() as i64, meta.ino() as i64, &mut f, &mut rep)?;
        db.conn.execute("UPDATE source_gaps SET resolved=1 WHERE source_id=?1 AND kind='pre_enrollment'", [&s.source_id])?;
        prev.captured_records += rep.records_captured - before;
    }
    drop(db);
    let r2 = sync_project_inner(ctx, reg, project, &SyncOpts { trigger: "import", budget: None, discover: false, scoped_discovery: false, dry_run: false }, true)?;
    prev.captured_records += r2.records_captured;
    prev.applied = true;
    let db = ProjectDb::open(project, 5000)?;
    crate::store::record_change(&db.conn, "import", "capture_floor", Some(&project.enrolled_at), Some(since), "explicit import", "human", None)?;
    Ok(prev)
}

#[cfg(test)]
mod pilot_tests {
    use super::*;

    #[test]
    fn claude_dir_name_matches_live_encoding() {
        // Observed live: /Users/<user.name>/Dev/ccmem-pilot -> -Users-<user-name>-Dev-ccmem-pilot
        assert_eq!(claude_project_dir_name(Path::new("/Users/a.b/Dev/x-y")), "-Users-a-b-Dev-x-y");
        assert_eq!(claude_project_dir_name(Path::new("/p/my_app v2")), "-p-my-app-v2");
    }
}
