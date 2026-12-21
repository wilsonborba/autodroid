-- External runs are passive history, independent of their caller-selected trigger.
ALTER TABLE runs ADD COLUMN is_external INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN metadata_json TEXT;
CREATE INDEX IF NOT EXISTS idx_external_runs_owner ON runs (user_uuid_id, created_at) WHERE is_external;
CREATE INDEX IF NOT EXISTS idx_active_run_steps ON run_steps (run_id) WHERE status = 'running';
