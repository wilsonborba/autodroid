-- AutoDroid v2 initial schema (PostgreSQL)
-- All column names follow snake_case and use user_uuid_id for Asodya account UUIDs.

CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    serial TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    manufacturer TEXT NULL,
    model TEXT NULL,
    android_version TEXT NULL,
    sdk_int INTEGER NULL,
    state TEXT NOT NULL DEFAULT 'offline',
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    active_transport_id TEXT NULL,
    capabilities_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_seen_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS device_transports (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    transport_type TEXT NOT NULL,
    endpoint TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 100,
    state TEXT NOT NULL DEFAULT 'disconnected',
    is_preferred BOOLEAN NOT NULL DEFAULT FALSE,
    last_connected_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(device_id, transport_type, endpoint)
);

CREATE TABLE IF NOT EXISTS device_groups (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    name TEXT NOT NULL UNIQUE,
    description TEXT NULL,
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS device_group_members (
    group_id TEXT NOT NULL REFERENCES device_groups(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    sort_order INTEGER NOT NULL DEFAULT 0,
    added_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (group_id, device_id)
);

CREATE TABLE IF NOT EXISTS allocation_policy (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    name TEXT NOT NULL UNIQUE,
    strategy TEXT NOT NULL DEFAULT 'round_robin',
    default_group_id TEXT NULL REFERENCES device_groups(id) ON DELETE SET NULL,
    max_concurrent_runs_per_device INTEGER NOT NULL DEFAULT 1,
    require_healthy_transport BOOLEAN NOT NULL DEFAULT TRUE,
    config_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    is_default BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS recorded_screens (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    package_name TEXT NOT NULL,
    activity_name TEXT NULL,
    fingerprint TEXT NOT NULL,
    structural_signature TEXT NOT NULL,
    title TEXT NULL,
    hierarchy_xml TEXT NULL,
    elements_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    metadata_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    first_seen_at TIMESTAMPTZ NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL,
    UNIQUE(package_name, fingerprint)
);

CREATE TABLE IF NOT EXISTS recorded_transitions (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    package_name TEXT NOT NULL,
    from_screen_id TEXT NOT NULL REFERENCES recorded_screens(id) ON DELETE CASCADE,
    to_screen_id TEXT NOT NULL REFERENCES recorded_screens(id) ON DELETE CASCADE,
    action_type TEXT NOT NULL,
    selector_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    is_dangerous BOOLEAN NOT NULL DEFAULT FALSE,
    success_count INTEGER NOT NULL DEFAULT 0,
    failure_count INTEGER NOT NULL DEFAULT 0,
    avg_duration_ms INTEGER NOT NULL DEFAULT 0,
    last_used_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS saved_flows (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    slug TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    description TEXT NULL,
    package_name TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    allow_dangerous_actions BOOLEAN NOT NULL DEFAULT FALSE,
    config_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS shared_steps (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    slug TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    description TEXT NULL,
    package_name TEXT NULL,
    action_type TEXT NOT NULL,
    selector_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    params_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    is_dangerous BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS flow_steps (
    id TEXT PRIMARY KEY,
    flow_id TEXT NOT NULL REFERENCES saved_flows(id) ON DELETE CASCADE,
    step_order INTEGER NOT NULL,
    name TEXT NOT NULL,
    shared_step_id TEXT NULL REFERENCES shared_steps(id) ON DELETE SET NULL,
    action_type TEXT NOT NULL,
    selector_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    params_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    expected_screen_id TEXT NULL REFERENCES recorded_screens(id) ON DELETE SET NULL,
    timeout_ms INTEGER NOT NULL DEFAULT 10000,
    max_retries INTEGER NOT NULL DEFAULT 0,
    is_dangerous BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(flow_id, step_order)
);

CREATE TABLE IF NOT EXISTS flow_inputs (
    id TEXT PRIMARY KEY,
    flow_id TEXT NOT NULL REFERENCES saved_flows(id) ON DELETE CASCADE,
    input_key TEXT NOT NULL,
    input_type TEXT NOT NULL DEFAULT 'string',
    is_required BOOLEAN NOT NULL DEFAULT TRUE,
    is_secret BOOLEAN NOT NULL DEFAULT FALSE,
    default_value_json JSONB NULL,
    description TEXT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(flow_id, input_key)
);

CREATE TABLE IF NOT EXISTS input_sets (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    flow_id TEXT NOT NULL REFERENCES saved_flows(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    values_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(flow_id, name)
);

CREATE TABLE IF NOT EXISTS runs (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    flow_id TEXT NULL REFERENCES saved_flows(id) ON DELETE SET NULL,
    input_set_id TEXT NULL REFERENCES input_sets(id) ON DELETE SET NULL,
    device_id TEXT NULL REFERENCES devices(id) ON DELETE SET NULL,
    device_group_id TEXT NULL REFERENCES device_groups(id) ON DELETE SET NULL,
    status TEXT NOT NULL DEFAULT 'queued',
    priority INTEGER NOT NULL DEFAULT 100,
    trigger_source TEXT NOT NULL DEFAULT 'api',
    input_payload_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    result_json JSONB NULL,
    error_code TEXT NULL,
    error_message TEXT NULL,
    scheduled_for TIMESTAMPTZ NULL,
    started_at TIMESTAMPTZ NULL,
    finished_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS run_steps (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    flow_step_id TEXT NULL REFERENCES flow_steps(id) ON DELETE SET NULL,
    step_order INTEGER NOT NULL,
    step_name TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    attempt INTEGER NOT NULL DEFAULT 1,
    screen_id TEXT NULL REFERENCES recorded_screens(id) ON DELETE SET NULL,
    output_json JSONB NULL,
    error_code TEXT NULL,
    error_message TEXT NULL,
    started_at TIMESTAMPTZ NULL,
    finished_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS run_events (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    run_step_id TEXT NULL REFERENCES run_steps(id) ON DELETE SET NULL,
    event_type TEXT NOT NULL,
    severity TEXT NOT NULL DEFAULT 'info',
    message TEXT NOT NULL,
    payload_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS pending_decisions (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    run_step_id TEXT NULL REFERENCES run_steps(id) ON DELETE SET NULL,
    decision_type TEXT NOT NULL,
    prompt TEXT NOT NULL,
    options_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    status TEXT NOT NULL DEFAULT 'pending',
    selected_option TEXT NULL,
    resolution_payload_json JSONB NULL,
    resolved_by_user_uuid_id TEXT NULL,
    expires_at TIMESTAMPTZ NULL,
    resolved_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS feedback_submissions (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    run_id TEXT NULL REFERENCES runs(id) ON DELETE SET NULL,
    flow_id TEXT NULL REFERENCES saved_flows(id) ON DELETE SET NULL,
    category TEXT NOT NULL,
    rating INTEGER NULL,
    comment TEXT NOT NULL,
    context_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS cloud_enrollment (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NULL,
    engine_id TEXT NOT NULL UNIQUE,
    cloud_base_url TEXT NOT NULL,
    enrollment_status TEXT NOT NULL DEFAULT 'pending',
    token_hash TEXT NULL,
    last_heartbeat_at TIMESTAMPTZ NULL,
    last_sync_at TIMESTAMPTZ NULL,
    metadata_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS cloud_engines (
    id TEXT PRIMARY KEY,
    user_uuid_id TEXT NOT NULL,
    name TEXT NOT NULL,
    hostname TEXT NULL,
    engine_version TEXT NULL,
    status TEXT NOT NULL DEFAULT 'offline',
    auth_token_hash TEXT NOT NULL,
    capabilities_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_heartbeat_at TIMESTAMPTZ NULL,
    enrolled_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS cloud_engine_devices (
    id TEXT PRIMARY KEY,
    engine_id TEXT NOT NULL REFERENCES cloud_engines(id) ON DELETE CASCADE,
    user_uuid_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    serial TEXT NOT NULL,
    display_name TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'offline',
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    transport_summary_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_seen_at TIMESTAMPTZ NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(engine_id, device_id)
);

CREATE TABLE IF NOT EXISTS cloud_engine_groups (
    id TEXT PRIMARY KEY,
    engine_id TEXT NOT NULL REFERENCES cloud_engines(id) ON DELETE CASCADE,
    user_uuid_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NULL,
    member_device_ids_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(engine_id, group_id)
);

CREATE TABLE IF NOT EXISTS cloud_engine_runs (
    id TEXT PRIMARY KEY,
    engine_id TEXT NOT NULL REFERENCES cloud_engines(id) ON DELETE CASCADE,
    user_uuid_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    flow_id TEXT NULL,
    device_id TEXT NULL,
    status TEXT NOT NULL,
    progress_percent INTEGER NOT NULL DEFAULT 0,
    summary_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    started_at TIMESTAMPTZ NULL,
    finished_at TIMESTAMPTZ NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(engine_id, run_id)
);

CREATE TABLE IF NOT EXISTS cloud_engine_decisions (
    id TEXT PRIMARY KEY,
    engine_id TEXT NOT NULL REFERENCES cloud_engines(id) ON DELETE CASCADE,
    user_uuid_id TEXT NOT NULL,
    decision_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    decision_type TEXT NOT NULL,
    prompt TEXT NOT NULL,
    options_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    status TEXT NOT NULL DEFAULT 'pending',
    selected_option TEXT NULL,
    resolved_at TIMESTAMPTZ NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE(engine_id, decision_id)
);

CREATE TABLE IF NOT EXISTS cloud_commands (
    id TEXT PRIMARY KEY,
    engine_id TEXT NOT NULL REFERENCES cloud_engines(id) ON DELETE CASCADE,
    user_uuid_id TEXT NOT NULL,
    command_type TEXT NOT NULL,
    payload_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    status TEXT NOT NULL DEFAULT 'queued',
    result_json JSONB NULL,
    error_message TEXT NULL,
    dispatched_at TIMESTAMPTZ NULL,
    completed_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS cloud_engine_stats (
    id TEXT PRIMARY KEY,
    engine_id TEXT NOT NULL REFERENCES cloud_engines(id) ON DELETE CASCADE,
    user_uuid_id TEXT NOT NULL,
    cpu_percent DOUBLE PRECISION NOT NULL DEFAULT 0,
    memory_used_mb BIGINT NOT NULL DEFAULT 0,
    memory_total_mb BIGINT NOT NULL DEFAULT 0,
    active_devices INTEGER NOT NULL DEFAULT 0,
    online_devices INTEGER NOT NULL DEFAULT 0,
    queued_runs INTEGER NOT NULL DEFAULT 0,
    running_runs INTEGER NOT NULL DEFAULT 0,
    metrics_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    captured_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_devices_user_uuid_id ON devices(user_uuid_id);
CREATE INDEX IF NOT EXISTS idx_devices_state ON devices(state);
CREATE INDEX IF NOT EXISTS idx_device_transports_device_id ON device_transports(device_id);
CREATE INDEX IF NOT EXISTS idx_recorded_screens_package_name ON recorded_screens(package_name);
CREATE INDEX IF NOT EXISTS idx_recorded_transitions_from_screen ON recorded_transitions(from_screen_id);
CREATE INDEX IF NOT EXISTS idx_recorded_transitions_to_screen ON recorded_transitions(to_screen_id);
CREATE INDEX IF NOT EXISTS idx_saved_flows_user_uuid_id ON saved_flows(user_uuid_id);
CREATE INDEX IF NOT EXISTS idx_flow_steps_flow_id ON flow_steps(flow_id);
CREATE INDEX IF NOT EXISTS idx_runs_status_priority ON runs(status, priority);
CREATE INDEX IF NOT EXISTS idx_runs_device_id ON runs(device_id);
CREATE INDEX IF NOT EXISTS idx_runs_user_uuid_id ON runs(user_uuid_id);
CREATE INDEX IF NOT EXISTS idx_run_steps_run_id ON run_steps(run_id);
CREATE INDEX IF NOT EXISTS idx_run_events_run_id ON run_events(run_id);
CREATE INDEX IF NOT EXISTS idx_pending_decisions_status ON pending_decisions(status);
CREATE INDEX IF NOT EXISTS idx_pending_decisions_run_id ON pending_decisions(run_id);
CREATE INDEX IF NOT EXISTS idx_feedback_submissions_run_id ON feedback_submissions(run_id);
CREATE INDEX IF NOT EXISTS idx_cloud_engines_user_uuid_id ON cloud_engines(user_uuid_id);
CREATE INDEX IF NOT EXISTS idx_cloud_engine_devices_engine_id ON cloud_engine_devices(engine_id);
CREATE INDEX IF NOT EXISTS idx_cloud_engine_groups_engine_id ON cloud_engine_groups(engine_id);
CREATE INDEX IF NOT EXISTS idx_cloud_engine_runs_engine_id_status ON cloud_engine_runs(engine_id, status);
CREATE INDEX IF NOT EXISTS idx_cloud_engine_decisions_engine_id_status ON cloud_engine_decisions(engine_id, status);
CREATE INDEX IF NOT EXISTS idx_cloud_commands_engine_id_status ON cloud_commands(engine_id, status);
CREATE INDEX IF NOT EXISTS idx_cloud_engine_stats_engine_id_captured ON cloud_engine_stats(engine_id, captured_at);
