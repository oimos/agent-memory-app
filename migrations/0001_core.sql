-- CCMEM project DB, migration 1: L2 capture, L1 index, sessions/sources, telemetry core.
-- Timestamps: UTC RFC 3339 text ("2026-12-28T00:00:00.000Z").
CREATE TABLE project_meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE sessions (
  session_id TEXT PRIMARY KEY,
  adapter TEXT NOT NULL,
  first_seen TEXT NOT NULL,
  last_activity TEXT,
  started_at TEXT,
  ended_at TEXT,
  model TEXT,
  state TEXT NOT NULL DEFAULT 'active',
  coverage TEXT NOT NULL DEFAULT 'unknown',
  last_prompt_id TEXT,
  bootstrap_injections INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE sources (
  source_id TEXT PRIMARY KEY,
  session_id TEXT,
  path TEXT NOT NULL UNIQUE,
  adapter TEXT NOT NULL,
  generation INTEGER NOT NULL DEFAULT 1,
  dev INTEGER,
  ino INTEGER,
  observed_size INTEGER NOT NULL DEFAULT 0,
  committed_offset INTEGER NOT NULL DEFAULT 0,
  prefix_fp TEXT,
  tail_fp TEXT,
  coverage_state TEXT NOT NULL DEFAULT 'pending',
  capture_floor TEXT,
  discovered_at TEXT NOT NULL,
  discovered_via TEXT NOT NULL,
  last_sync TEXT,
  last_error TEXT,
  partial_tail_bytes INTEGER NOT NULL DEFAULT 0,
  floor_reached INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE source_generations (
  source_id TEXT NOT NULL REFERENCES sources(source_id) ON DELETE CASCADE,
  generation INTEGER NOT NULL,
  started_at TEXT NOT NULL,
  reason TEXT NOT NULL,
  prev_committed_offset INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (source_id, generation)
);

CREATE TABLE source_gaps (
  gap_id INTEGER PRIMARY KEY,
  source_id TEXT NOT NULL REFERENCES sources(source_id) ON DELETE CASCADE,
  generation INTEGER NOT NULL,
  byte_start INTEGER NOT NULL,
  byte_end INTEGER,
  kind TEXT NOT NULL,
  detail TEXT,
  detected_at TEXT NOT NULL,
  resolved INTEGER NOT NULL DEFAULT 0,
  UNIQUE (source_id, generation, byte_start, kind)
);

-- L2: original captured record bytes (including line terminator). Canonical evidence.
CREATE TABLE raw_records (
  id INTEGER PRIMARY KEY,
  record_id TEXT NOT NULL UNIQUE,
  source_id TEXT NOT NULL REFERENCES sources(source_id),
  generation INTEGER NOT NULL,
  byte_start INTEGER NOT NULL,
  byte_end INTEGER NOT NULL,
  raw_bytes BLOB NOT NULL,
  hash TEXT NOT NULL,
  line_ending TEXT NOT NULL,
  parse_state TEXT NOT NULL,
  record_ts TEXT,
  captured_at TEXT NOT NULL,
  UNIQUE (source_id, generation, byte_start)
);

CREATE TABLE hook_observations (
  observation_id TEXT PRIMARY KEY,
  session_id TEXT,
  prompt_id TEXT,
  hook_name TEXT NOT NULL,
  hook_source TEXT,
  observed_at TEXT NOT NULL,
  payload TEXT,
  payload_policy TEXT NOT NULL,
  linkage TEXT NOT NULL,
  confidence TEXT NOT NULL,
  dedup_key TEXT
);

-- L1 projection of L2 records (rebuildable).
CREATE TABLE events (
  id INTEGER PRIMARY KEY,
  event_id TEXT NOT NULL UNIQUE,
  raw_record_id TEXT REFERENCES raw_records(record_id),
  observation_id TEXT REFERENCES hook_observations(observation_id),
  session_id TEXT,
  source_id TEXT,
  seq INTEGER NOT NULL,
  ts TEXT,
  role TEXT,
  kind TEXT NOT NULL,
  text TEXT NOT NULL,
  text_chars INTEGER NOT NULL,
  text_truncated INTEGER NOT NULL DEFAULT 0,
  tool_name TEXT,
  model TEXT,
  record_uuid TEXT,
  parent_uuid TEXT,
  flags TEXT NOT NULL DEFAULT '[]',
  content_hash TEXT NOT NULL,
  internal INTEGER NOT NULL DEFAULT 0,
  CHECK (raw_record_id IS NOT NULL OR observation_id IS NOT NULL)
);
CREATE INDEX events_session_seq ON events(session_id, source_id, seq);
CREATE INDEX events_ts ON events(ts);
CREATE INDEX events_uuid ON events(record_uuid);

CREATE TABLE tool_uses (
  tool_use_id TEXT PRIMARY KEY,
  event_id TEXT NOT NULL,
  tool_name TEXT,
  is_ccmem INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE search_docs (
  id INTEGER PRIMARY KEY,
  doc_id TEXT NOT NULL UNIQUE,
  event_id TEXT REFERENCES events(event_id),
  summary_id TEXT,
  kind TEXT NOT NULL,
  ts TEXT,
  chunk INTEGER NOT NULL DEFAULT 0,
  char_start INTEGER NOT NULL DEFAULT 0,
  char_end INTEGER NOT NULL DEFAULT 0,
  text TEXT NOT NULL,
  excluded INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX search_docs_event ON search_docs(event_id);

CREATE VIRTUAL TABLE docs_fts USING fts5(text, content='search_docs', content_rowid='id', tokenize='unicode61 remove_diacritics 2');
CREATE VIRTUAL TABLE docs_tri USING fts5(text, content='search_docs', content_rowid='id', tokenize='trigram');

CREATE TABLE index_pending (
  id INTEGER PRIMARY KEY,
  ref_kind TEXT NOT NULL,
  ref_id TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'pending',
  last_error TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (ref_kind, ref_id)
);

CREATE TABLE topics (
  name TEXT PRIMARY KEY,
  aliases TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL
);
