-- External runs are passive history, independent of their caller-selected trigger.
ALTER TABLE runs ADD COLUMN IF NOT EXISTS is_external BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS metadata_json JSONB;
CREATE INDEX IF NOT EXISTS idx_external_runs_owner ON runs (user_uuid_id, created_at) WHERE is_external;
CREATE INDEX IF NOT EXISTS idx_active_run_steps ON run_steps (run_id) WHERE status = 'running';
