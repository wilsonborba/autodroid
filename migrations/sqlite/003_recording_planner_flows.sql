-- AutoDroid v2 recording, weighted Dijkstra planner, and composable flows schema (SQLite)

ALTER TABLE recorded_screens ADD COLUMN app_version TEXT NULL;
ALTER TABLE recorded_screens ADD COLUMN android_version TEXT NULL;
ALTER TABLE recorded_screens ADD COLUMN device_id TEXT NULL;

ALTER TABLE recorded_transitions ADD COLUMN unknown_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE recorded_transitions ADD COLUMN wrong_screen_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE recorded_transitions ADD COLUMN recovery_ms_avg REAL NOT NULL DEFAULT 0.0;
ALTER TABLE recorded_transitions ADD COLUMN ewma_duration_ms REAL NOT NULL DEFAULT 0.0;
ALTER TABLE recorded_transitions ADD COLUMN repeatable INTEGER NOT NULL DEFAULT 1;
ALTER TABLE recorded_transitions ADD COLUMN is_relaunch INTEGER NOT NULL DEFAULT 0;
ALTER TABLE recorded_transitions ADD COLUMN last_app_version TEXT NULL;
ALTER TABLE recorded_transitions ADD COLUMN last_android_version TEXT NULL;
ALTER TABLE recorded_transitions ADD COLUMN last_device_id TEXT NULL;
ALTER TABLE recorded_transitions ADD COLUMN last_outcome_kind TEXT NULL;

ALTER TABLE flow_inputs ADD COLUMN branch_name TEXT NULL;

ALTER TABLE flow_steps ADD COLUMN child_flow_id TEXT NULL REFERENCES saved_flows(id) ON DELETE SET NULL;
ALTER TABLE flow_steps ADD COLUMN repeatable INTEGER NOT NULL DEFAULT 1;

ALTER TABLE run_steps ADD COLUMN child_flow_id TEXT NULL;
ALTER TABLE run_steps ADD COLUMN app_package TEXT NULL;

CREATE TABLE IF NOT EXISTS action_observations (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    run_id TEXT NULL,
    device_id TEXT NULL,
    package_name TEXT NOT NULL,
    app_version TEXT NULL,
    android_version TEXT NULL,
    from_screen_id TEXT NULL REFERENCES recorded_screens(id) ON DELETE SET NULL,
    to_screen_id TEXT NULL REFERENCES recorded_screens(id) ON DELETE SET NULL,
    expected_screen_id TEXT NULL REFERENCES recorded_screens(id) ON DELETE SET NULL,
    transition_id TEXT NULL REFERENCES recorded_transitions(id) ON DELETE SET NULL,
    from_fingerprint TEXT NULL,
    to_fingerprint TEXT NULL,
    action_type TEXT NOT NULL,
    selector_json TEXT NOT NULL DEFAULT '{}',
    action_payload_json TEXT NOT NULL DEFAULT '{}',
    outcome_kind TEXT NOT NULL,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    recovery_ms INTEGER NOT NULL DEFAULT 0,
    repeatable INTEGER NOT NULL DEFAULT 1,
    is_dangerous INTEGER NOT NULL DEFAULT 0,
    context_json TEXT NOT NULL DEFAULT '{}',
    observed_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_action_observations_package_observed ON action_observations(package_name, observed_at);
CREATE INDEX IF NOT EXISTS idx_action_observations_transition ON action_observations(transition_id);
CREATE INDEX IF NOT EXISTS idx_action_observations_outcome ON action_observations(outcome_kind);
CREATE INDEX IF NOT EXISTS idx_recorded_transitions_pkg_from ON recorded_transitions(package_name, from_screen_id);
CREATE INDEX IF NOT EXISTS idx_saved_flows_pkg_name ON saved_flows(package_name, name);
CREATE INDEX IF NOT EXISTS idx_flow_inputs_flow_id ON flow_inputs(flow_id);
