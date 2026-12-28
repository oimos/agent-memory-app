-- Migration 2: telemetry (metadata only by default).
CREATE TABLE sync_runs (
  run_id TEXT PRIMARY KEY,
  trigger TEXT NOT NULL,
  started_at TEXT NOT NULL,
  ended_at TEXT,
  sources_scanned INTEGER NOT NULL DEFAULT 0,
  records_captured INTEGER NOT NULL DEFAULT 0,
  bytes_captured INTEGER NOT NULL DEFAULT 0,
  malformed INTEGER NOT NULL DEFAULT 0,
  duplicates_skipped INTEGER NOT NULL DEFAULT 0,
  pre_enrollment_skipped INTEGER NOT NULL DEFAULT 0,
  partial_tails INTEGER NOT NULL DEFAULT 0,
  rewrites_detected INTEGER NOT NULL DEFAULT 0,
  missing_sources INTEGER NOT NULL DEFAULT 0,
  errors INTEGER NOT NULL DEFAULT 0,
  error_class TEXT,
  freshness TEXT NOT NULL DEFAULT 'unknown',
  wall_ms REAL,
  user_cpu_ms REAL,
  sys_cpu_ms REAL,
  peak_rss_bytes INTEGER,
  lock_wait_ms REAL
);

CREATE TABLE resource_samples (
  sample_id TEXT PRIMARY KEY,
  command TEXT NOT NULL,
  ts TEXT NOT NULL,
  wall_ms REAL,
  user_cpu_ms REAL,
  sys_cpu_ms REAL,
  peak_rss_bytes INTEGER,
  platform TEXT NOT NULL,
  measurement TEXT NOT NULL
);

CREATE TABLE retrieval_ops (
  op_id TEXT PRIMARY KEY,
  trace_id TEXT NOT NULL,
  session_id TEXT,
  prompt_id TEXT,
  correlation TEXT NOT NULL,
  actor TEXT NOT NULL,
  command TEXT NOT NULL,
  strategy TEXT,
  index_generation TEXT,
  derived_generation TEXT,
  ts TEXT NOT NULL,
  query_hash TEXT,
  query_text TEXT,
  topic TEXT,
  filters TEXT,
  result_count INTEGER NOT NULL DEFAULT 0,
  returned_bytes INTEGER NOT NULL DEFAULT 0,
  estimated_tokens INTEGER NOT NULL DEFAULT 0,
  truncated INTEGER NOT NULL DEFAULT 0,
  freshness TEXT,
  elapsed_ms REAL,
  status TEXT NOT NULL,
  error_class TEXT,
  outcome TEXT NOT NULL DEFAULT 'unknown'
);
CREATE INDEX retrieval_ops_ts ON retrieval_ops(ts);
CREATE INDEX retrieval_ops_trace ON retrieval_ops(trace_id);

CREATE TABLE retrieval_hits (
  op_id TEXT NOT NULL REFERENCES retrieval_ops(op_id) ON DELETE CASCADE,
  rank INTEGER NOT NULL,
  event_id TEXT,
  doc_id TEXT,
  item_id TEXT,
  hit_kind TEXT NOT NULL,
  score_method TEXT,
  score REAL,
  PRIMARY KEY (op_id, rank)
);
CREATE INDEX retrieval_hits_event ON retrieval_hits(event_id);

CREATE TABLE usage_observations (
  obs_id TEXT PRIMARY KEY,
  source TEXT NOT NULL,
  event_id TEXT,
  session_id TEXT,
  job_id TEXT,
  provider TEXT,
  model TEXT,
  request_key TEXT NOT NULL,
  input_tokens INTEGER,
  output_tokens INTEGER,
  cache_read_tokens INTEGER,
  cache_write_tokens INTEGER,
  estimated INTEGER NOT NULL DEFAULT 0,
  raw_schema TEXT NOT NULL,
  dedup_confidence TEXT NOT NULL,
  ts TEXT,
  UNIQUE (source, request_key)
);

CREATE TABLE feedback (
  feedback_id TEXT PRIMARY KEY,
  trace_id TEXT NOT NULL,
  op_id TEXT,
  rating TEXT NOT NULL,
  reason_category TEXT,
  reason_text TEXT,
  actor TEXT NOT NULL,
  ts TEXT NOT NULL
);

CREATE TABLE injections (
  id INTEGER PRIMARY KEY,
  session_id TEXT,
  ts TEXT NOT NULL,
  hook_source TEXT,
  mode TEXT NOT NULL,
  bytes INTEGER NOT NULL,
  estimated_tokens INTEGER NOT NULL,
  item_count INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE change_log (
  change_id TEXT PRIMARY KEY,
  ts TEXT NOT NULL,
  kind TEXT NOT NULL,
  target TEXT NOT NULL,
  prior TEXT,
  new TEXT,
  reason TEXT,
  actor TEXT NOT NULL,
  evidence TEXT
);

CREATE TABLE purge_log (
  purge_id TEXT PRIMARY KEY,
  ts TEXT NOT NULL,
  scope TEXT NOT NULL,
  counts TEXT NOT NULL,
  actor TEXT NOT NULL
);

CREATE TABLE exports_log (
  export_id TEXT PRIMARY KEY,
  ts TEXT NOT NULL,
  profile TEXT NOT NULL,
  out_path TEXT NOT NULL,
  period_start TEXT,
  period_end TEXT,
  files INTEGER NOT NULL
);
