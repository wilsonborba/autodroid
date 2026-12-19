-- AutoDroid v2 recording, weighted Dijkstra planner, and composable flows schema (PostgreSQL)

ALTER TABLE recorded_screens ADD COLUMN IF NOT EXISTS app_version TEXT NULL;
ALTER TABLE recorded_screens ADD COLUMN IF NOT EXISTS android_version TEXT NULL;
ALTER TABLE recorded_screens ADD COLUMN IF NOT EXISTS device_id TEXT NULL;

ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS unknown_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS wrong_screen_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS recovery_ms_avg DOUBLE PRECISION NOT NULL DEFAULT 0.0;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS ewma_duration_ms DOUBLE PRECISION NOT NULL DEFAULT 0.0;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS repeatable BOOLEAN NOT NULL DEFAULT TRUE;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS is_relaunch BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS last_app_version TEXT NULL;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS last_android_version TEXT NULL;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS last_device_id TEXT NULL;
ALTER TABLE recorded_transitions ADD COLUMN IF NOT EXISTS last_outcome_kind TEXT NULL;

ALTER TABLE flow_inputs ADD COLUMN IF NOT EXISTS branch_name TEXT NULL;

ALTER TABLE flow_steps ADD COLUMN IF NOT EXISTS child_flow_id TEXT NULL REFERENCES saved_flows(id) ON DELETE SET NULL;
ALTER TABLE flow_steps ADD COLUMN IF NOT EXISTS repeatable BOOLEAN NOT NULL DEFAULT TRUE;

ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS child_flow_id TEXT NULL;
ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS app_package TEXT NULL;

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
    selector_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    action_payload_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    outcome_kind TEXT NOT NULL,
    duration_ms BIGINT NOT NULL DEFAULT 0,
    recovery_ms BIGINT NOT NULL DEFAULT 0,
    repeatable BOOLEAN NOT NULL DEFAULT TRUE,
    is_dangerous BOOLEAN NOT NULL DEFAULT FALSE,
    context_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    observed_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_action_observations_package_observed ON action_observations(package_name, observed_at);
CREATE INDEX IF NOT EXISTS idx_action_observations_transition ON action_observations(transition_id);
CREATE INDEX IF NOT EXISTS idx_action_observations_outcome ON action_observations(outcome_kind);
CREATE INDEX IF NOT EXISTS idx_recorded_transitions_pkg_from ON recorded_transitions(package_name, from_screen_id);
CREATE INDEX IF NOT EXISTS idx_saved_flows_pkg_name ON saved_flows(package_name, name);
CREATE INDEX IF NOT EXISTS idx_flow_inputs_flow_id ON flow_inputs(flow_id);
