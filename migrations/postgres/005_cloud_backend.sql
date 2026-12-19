-- AutoDroid v2 cloud backend extensions (PostgreSQL)
-- Adds disconnect audit, allocation policy, queue control, and communication status fields.

ALTER TABLE cloud_engines ADD COLUMN IF NOT EXISTS disconnected_by TEXT NULL;
ALTER TABLE cloud_engines ADD COLUMN IF NOT EXISTS disconnected_at TIMESTAMPTZ NULL;
ALTER TABLE cloud_engines ADD COLUMN IF NOT EXISTS allocation_policy_json JSONB NOT NULL DEFAULT '{}'::jsonb;
ALTER TABLE cloud_engines ADD COLUMN IF NOT EXISTS queue_paused BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE cloud_engines ADD COLUMN IF NOT EXISTS last_error_code TEXT NULL;
ALTER TABLE cloud_engines ADD COLUMN IF NOT EXISTS last_error_text TEXT NULL;

ALTER TABLE cloud_commands ADD COLUMN IF NOT EXISTS error_code TEXT NULL;

ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS engine_name TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS engine_token TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS engine_token_hash TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS communication_status TEXT NOT NULL DEFAULT 'standalone';
ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS disconnected_by TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS disconnected_at TIMESTAMPTZ NULL;
ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS last_error_code TEXT NULL;
ALTER TABLE cloud_enrollment ADD COLUMN IF NOT EXISTS last_error_text TEXT NULL;

CREATE INDEX IF NOT EXISTS idx_cloud_engines_status ON cloud_engines(status);
CREATE INDEX IF NOT EXISTS idx_cloud_enrollment_status ON cloud_enrollment(enrollment_status);
