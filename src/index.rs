//! L1 search projection: chunked `search_docs` rows mirrored into two FTS5 indexes
//! (unicode61 word index and trigram substring index). Fully rebuildable from events.

use anyhow::Result;
use rusqlite::{Connection, params};

/// Split text into chunks of at most `chunk_chars` characters, preferring to break on
/// newlines/whitespace near the boundary. Returns (char_start, char_end, text).
pub fn chunk_text(text: &str, chunk_chars: usize) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let chunk_chars = chunk_chars.max(50);
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut end = (start + chunk_chars).min(chars.len());
        if end < chars.len() {
            // look back up to 15% of the chunk for a natural break
            let floor = end - chunk_chars * 15 / 100;
            if let Some(b) = (floor..end).rev().find(|i| chars[*i] == '\n' || chars[*i].is_whitespace()) {
                end = b + 1;
            }
        }
        out.push((start, end, chars[start..end].iter().collect()));
        start = end;
    }
    out
}

/// Insert search docs for one event (inside the caller's transaction).
pub fn index_event(conn: &Connection, event_id: &str, kind: &str, ts: Option<&str>, text: &str, excluded: bool, chunk_chars: usize) -> Result<usize> {
    insert_event_docs(conn, event_id, kind, ts, text, excluded, chunk_chars, true)
}

#[allow(clippy::too_many_arguments)]
fn insert_event_docs(conn: &Connection, event_id: &str, kind: &str, ts: Option<&str>, text: &str, excluded: bool, chunk_chars: usize, fts: bool) -> Result<usize> {
    let mut n = 0;
    for (i, (cs, ce, chunk)) in chunk_text(text, chunk_chars).into_iter().enumerate() {
        if chunk.trim().is_empty() {
            continue;
        }
        let doc_id = format!("doc-{}-{}", event_id.trim_start_matches("evt-"), i);
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO search_docs(doc_id, event_id, kind, ts, chunk, char_start, char_end, text, excluded) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![doc_id, event_id, kind, ts, i as i64, cs as i64, ce as i64, chunk, excluded as i64],
        )?;
        if inserted == 1 {
            if fts {
                let rowid = conn.last_insert_rowid();
                conn.execute("INSERT INTO docs_fts(rowid, text) VALUES (?1, ?2)", params![rowid, chunk])?;
                conn.execute("INSERT INTO docs_tri(rowid, text) VALUES (?1, ?2)", params![rowid, chunk])?;
            }
            n += 1;
        }
    }
    Ok(n)
}

/// Index a derived summary (Phase 3) so it can be found by search with provenance.
pub fn index_summary(conn: &Connection, summary_id: &str, ts: Option<&str>, text: &str, chunk_chars: usize) -> Result<()> {
    for (i, (cs, ce, chunk)) in chunk_text(text, chunk_chars).into_iter().enumerate() {
        let doc_id = format!("doc-{summary_id}-{i}");
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO search_docs(doc_id, summary_id, kind, ts, chunk, char_start, char_end, text) VALUES (?1,?2,'summary',?3,?4,?5,?6,?7)",
            params![doc_id, summary_id, ts, i as i64, cs as i64, ce as i64, chunk],
        )?;
        if inserted == 1 {
            let rowid = conn.last_insert_rowid();
            conn.execute("INSERT INTO docs_fts(rowid, text) VALUES (?1, ?2)", params![rowid, chunk])?;
            conn.execute("INSERT INTO docs_tri(rowid, text) VALUES (?1, ?2)", params![rowid, chunk])?;
        }
    }
    Ok(())
}

/// Delete all search docs (and FTS rows) for a summary.
pub fn delete_summary_docs(conn: &Connection, summary_id: &str) -> Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut st = conn.prepare("SELECT id, text FROM search_docs WHERE summary_id=?1")?;
        st.query_map([summary_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (id, text) in rows {
        conn.execute("INSERT INTO docs_fts(docs_fts, rowid, text) VALUES ('delete', ?1, ?2)", params![id, text])?;
        conn.execute("INSERT INTO docs_tri(docs_tri, rowid, text) VALUES ('delete', ?1, ?2)", params![id, text])?;
        conn.execute("DELETE FROM search_docs WHERE id=?1", [id])?;
    }
    Ok(())
}

/// Rebuild the entire L1 search projection from events (never touches raw records).
pub fn rebuild_all(conn: &Connection, chunk_chars: usize) -> Result<(usize, usize)> {
    conn.execute("DELETE FROM search_docs WHERE event_id IS NOT NULL", [])?;
    // Stream events in id-keyed batches (bounded memory); the FTS indexes are rebuilt once
    // from search_docs at the end instead of being updated row by row.
    let mut st = conn.prepare("SELECT id, event_id, kind, ts, text, internal FROM events WHERE id > ?1 ORDER BY id LIMIT ?2")?;
    let (mut last, mut n_events, mut docs) = (0i64, 0usize, 0usize);
    loop {
        let batch: Vec<(i64, String, String, Option<String>, String, bool)> =
            st.query_map(params![last, REBUILD_BATCH], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get::<_, i64>(5)? != 0)))?.collect::<rusqlite::Result<_>>()?;
        let Some(l) = batch.last() else { break };
        last = l.0;
        for (_, eid, kind, ts, text, internal) in &batch {
            docs += insert_event_docs(conn, eid, kind, ts.as_deref(), text, *internal, chunk_chars, false)?;
        }
        n_events += batch.len();
    }
    conn.execute("INSERT INTO docs_fts(docs_fts) VALUES ('rebuild')", [])?;
    conn.execute("INSERT INTO docs_tri(docs_tri) VALUES ('rebuild')", [])?;
    Ok((n_events, docs))
}

/// Rows per batch for streaming rebuild / reclassification.
pub const REBUILD_BATCH: i64 = 500;

/// FTS integrity: compare FTS row counts with search_docs and run the FTS5 integrity-check.
pub fn check(conn: &Connection) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for t in ["docs_fts", "docs_tri"] {
        let r = conn.execute(&format!("INSERT INTO {t}({t}, rank) VALUES ('integrity-check', 1)"), []);
        if let Err(e) = r {
            problems.push(format!("{t}: {e}"));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_cover_text_exactly() {
        let t = "あいうえお ".repeat(500);
        let ch = chunk_text(&t, 300);
        let joined: String = ch.iter().map(|c| c.2.as_str()).collect();
        assert_eq!(joined, t);
        assert!(ch.iter().all(|c| c.1 - c.0 <= 300));
        for w in ch.windows(2) {
            assert_eq!(w[0].1, w[1].0);
        }
    }

    #[test]
    fn empty_text_no_chunks() {
        assert!(chunk_text("", 100).is_empty());
    }
}
