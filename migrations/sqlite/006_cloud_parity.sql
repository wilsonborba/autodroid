-- AutoDroid v2 cloud parity projections (SQLite)
-- Stores engine catalog projections and detailed run progress/steps/events snapshots.

ALTER TABLE cloud_engines ADD COLUMN catalog_json TEXT NOT NULL DEFAULT '{}';

ALTER TABLE cloud_engine_runs ADD COLUMN progress_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE cloud_engine_runs ADD COLUMN steps_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE cloud_engine_runs ADD COLUMN events_json TEXT NOT NULL DEFAULT '[]';
