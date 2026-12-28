-- Migration 3: derived memory generations (L0/L1 derived), jobs, snapshots.
CREATE TABLE derived_generations (
  generation_id TEXT PRIMARY KEY,
  parent_id TEXT,
  kind TEXT NOT NULL,
  created_at TEXT NOT NULL,
  corpus_cutoff_rowid INTEGER NOT NULL DEFAULT 0,
  corpus_digest TEXT,
  config_hash TEXT,
  prompt_versions TEXT,
  model TEXT,
  code_version TEXT NOT NULL,
  status TEXT NOT NULL,
  activated_at TEXT,
  manifest TEXT
);

CREATE TABLE memory_items (
  id INTEGER PRIMARY KEY,
  item_id TEXT NOT NULL,
  generation_id TEXT NOT NULL REFERENCES derived_generations(generation_id),
  kind TEXT NOT NULL,
  topic TEXT,
  statement TEXT NOT NULL,
  status TEXT NOT NULL,
  confidence TEXT NOT NULL,
  origin TEXT NOT NULL,
  effective_at TEXT,
  last_verified TEXT,
  expires_at TEXT,
  pinned INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'active',
  supersedes TEXT NOT NULL DEFAULT '[]',
  conflicts TEXT NOT NULL DEFAULT '[]',
  version INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  source_digest TEXT,
  UNIQUE (generation_id, item_id)
);
CREATE INDEX memory_items_topic ON memory_items(generation_id, topic);

CREATE TABLE summaries (
  id INTEGER PRIMARY KEY,
  summary_id TEXT NOT NULL,
  generation_id TEXT NOT NULL REFERENCES derived_generations(generation_id),
  session_id TEXT,
  text TEXT NOT NULL,
  time_start TEXT,
  time_end TEXT,
  source_digest TEXT,
  origin TEXT NOT NULL,
  UNIQUE (generation_id, summary_id)
);

CREATE TABLE working_sets (
  generation_id TEXT NOT NULL REFERENCES derived_generations(generation_id),
  topic TEXT NOT NULL,
  version INTEGER NOT NULL,
  text TEXT NOT NULL,
  estimated_tokens INTEGER NOT NULL,
  item_ids TEXT NOT NULL,
  built_at TEXT NOT NULL,
  PRIMARY KEY (generation_id, topic)
);

CREATE TABLE evidence_links (
  generation_id TEXT NOT NULL,
  derived_kind TEXT NOT NULL,
  derived_id TEXT NOT NULL,
  event_id TEXT NOT NULL,
  relation TEXT NOT NULL,
  range_json TEXT,
  PRIMARY KEY (generation_id, derived_kind, derived_id, event_id)
);
CREATE INDEX evidence_links_event ON evidence_links(event_id);

CREATE TABLE item_access (
  id INTEGER PRIMARY KEY,
  item_id TEXT NOT NULL,
  op_id TEXT,
  ts TEXT NOT NULL,
  kind TEXT NOT NULL
);

CREATE TABLE jobs (
  job_id TEXT PRIMARY KEY,
  job_type TEXT NOT NULL,
  idempotency_key TEXT NOT NULL UNIQUE,
  state TEXT NOT NULL,
  input_digest TEXT NOT NULL,
  input_ranges TEXT NOT NULL,
  prior_generation TEXT,
  target_generation TEXT,
  lease_owner TEXT,
  lease_expires TEXT,
  attempts INTEGER NOT NULL DEFAULT 0,
  max_attempts INTEGER NOT NULL DEFAULT 3,
  next_eligible_at TEXT,
  reservation_id TEXT,
  provider TEXT,
  model TEXT,
  prompt_version TEXT NOT NULL,
  schema_version INTEGER NOT NULL,
  est_input_tokens INTEGER NOT NULL DEFAULT 0,
  paused INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  result TEXT,
  last_error TEXT
);

CREATE TABLE encode_cursor (
  session_id TEXT PRIMARY KEY,
  last_seq INTEGER NOT NULL,
  last_job_id TEXT
);

CREATE TABLE snapshots (
  snapshot_id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  cutoff_rowid INTEGER NOT NULL,
  record_count INTEGER NOT NULL,
  corpus_digest TEXT NOT NULL,
  generation_id TEXT,
  config TEXT NOT NULL,
  status TEXT NOT NULL,
  note TEXT
);
