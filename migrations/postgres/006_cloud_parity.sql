-- AutoDroid v2 cloud parity projections (PostgreSQL)
-- Stores engine catalog projections and detailed run progress/steps/events snapshots.

ALTER TABLE cloud_engines ADD COLUMN IF NOT EXISTS catalog_json JSONB NOT NULL DEFAULT '{}'::jsonb;

ALTER TABLE cloud_engine_runs ADD COLUMN IF NOT EXISTS progress_json JSONB NOT NULL DEFAULT '{}'::jsonb;
ALTER TABLE cloud_engine_runs ADD COLUMN IF NOT EXISTS steps_json JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE cloud_engine_runs ADD COLUMN IF NOT EXISTS events_json JSONB NOT NULL DEFAULT '[]'::jsonb;
