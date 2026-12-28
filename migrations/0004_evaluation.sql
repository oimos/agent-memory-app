-- Migration 4: replay/evaluation runs, improvement candidates, reviewed settings.
CREATE TABLE eval_runs (
  run_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  created_at TEXT NOT NULL,
  dataset_digest TEXT,
  dataset_id TEXT,
  snapshot_id TEXT,
  strategy TEXT,
  mode TEXT,
  k INTEGER,
  metrics TEXT NOT NULL,
  manifest TEXT NOT NULL,
  status TEXT NOT NULL
);

CREATE TABLE eval_cases (
  run_id TEXT NOT NULL REFERENCES eval_runs(run_id) ON DELETE CASCADE,
  case_id TEXT NOT NULL,
  split TEXT,
  task_type TEXT,
  result TEXT NOT NULL,
  PRIMARY KEY (run_id, case_id)
);

CREATE TABLE eval_results (
  run_id TEXT NOT NULL REFERENCES eval_runs(run_id) ON DELETE CASCADE,
  scope TEXT NOT NULL,
  metric TEXT NOT NULL,
  value REAL,
  denominator INTEGER,
  PRIMARY KEY (run_id, scope, metric)
);

CREATE TABLE candidates (
  candidate_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  created_at TEXT NOT NULL,
  signal TEXT,
  hypothesis TEXT NOT NULL,
  proposal TEXT NOT NULL,
  metric_target TEXT,
  risk TEXT,
  eval_refs TEXT NOT NULL DEFAULT '[]',
  status TEXT NOT NULL,
  reviewer TEXT,
  decision_at TEXT,
  rollback_pointer TEXT,
  generation_id TEXT
);

CREATE TABLE project_settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  change_id TEXT
);
