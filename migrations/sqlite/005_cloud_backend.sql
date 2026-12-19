-- AutoDroid v2 cloud backend extensions (SQLite)
-- Adds disconnect audit, allocation policy, queue control, and communication status fields.

ALTER TABLE cloud_engines ADD COLUMN disconnected_by TEXT NULL;
ALTER TABLE cloud_engines ADD COLUMN disconnected_at TEXT NULL;
ALTER TABLE cloud_engines ADD COLUMN allocation_policy_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE cloud_engines ADD COLUMN queue_paused INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cloud_engines ADD COLUMN last_error_code TEXT NULL;
ALTER TABLE cloud_engines ADD COLUMN last_error_text TEXT NULL;

ALTER TABLE cloud_commands ADD COLUMN error_code TEXT NULL;

ALTER TABLE cloud_enrollment ADD COLUMN engine_name TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN engine_token TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN engine_token_hash TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN communication_status TEXT NOT NULL DEFAULT 'standalone';
ALTER TABLE cloud_enrollment ADD COLUMN disconnected_by TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN disconnected_at TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN last_error_code TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN last_error_text TEXT NULL;

CREATE INDEX IF NOT EXISTS idx_cloud_engines_status ON cloud_engines(status);
CREATE INDEX IF NOT EXISTS idx_cloud_enrollment_status ON cloud_enrollment(enrollment_status);
