-- AutoDroid v2 migration 007: CouchDB schema registry and observation references (PostgreSQL)

CREATE TABLE IF NOT EXISTS schema_versions (
    id TEXT PRIMARY KEY,
    doc_type TEXT NOT NULL,
    schema_version TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('draft', 'published', 'deprecated')),
    schema_json JSONB NOT NULL,
    description TEXT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    published_at TIMESTAMPTZ NULL,
    UNIQUE(doc_type, schema_version)
);

CREATE INDEX IF NOT EXISTS idx_schema_versions_doc_type_status
    ON schema_versions(doc_type, status);

ALTER TABLE action_observations ADD COLUMN IF NOT EXISTS couchdb_doc_id TEXT NULL;
ALTER TABLE action_observations ADD COLUMN IF NOT EXISTS couchdb_doc_rev TEXT NULL;
ALTER TABLE action_observations ADD COLUMN IF NOT EXISTS schema_version TEXT NULL;

CREATE INDEX IF NOT EXISTS idx_action_observations_couchdb_doc_id
    ON action_observations(couchdb_doc_id);

INSERT INTO schema_versions (
    id,
    doc_type,
    schema_version,
    status,
    schema_json,
    description,
    created_at,
    published_at
) VALUES (
    'sch_observation_v1_0_0',
    'observation',
    '1.0.0',
    'published',
    '{
        "type": "object",
        "additional_properties": false,
        "required": [
            "id",
            "package_name",
            "action_type",
            "outcome_kind",
            "duration_ms",
            "recovery_ms",
            "repeatable",
            "is_dangerous",
            "observed_at"
        ],
        "properties": {
            "id": { "type": "string", "nullable": false },
            "user_uuid_id": { "type": "string", "nullable": true },
            "run_id": { "type": "string", "nullable": true },
            "device_id": { "type": "string", "nullable": true },
            "package_name": { "type": "string", "nullable": false },
            "app_version": { "type": "string", "nullable": true },
            "android_version": { "type": "string", "nullable": true },
            "from_screen_id": { "type": "string", "nullable": true },
            "to_screen_id": { "type": "string", "nullable": true },
            "expected_screen_id": { "type": "string", "nullable": true },
            "transition_id": { "type": "string", "nullable": true },
            "from_fingerprint": { "type": "string", "nullable": true },
            "to_fingerprint": { "type": "string", "nullable": true },
            "action_type": { "type": "string", "nullable": false },
            "selector": { "type": "object", "nullable": true },
            "action_payload": { "type": "object", "nullable": true },
            "outcome_kind": { "type": "string", "nullable": false },
            "duration_ms": { "type": "integer", "nullable": false },
            "recovery_ms": { "type": "integer", "nullable": false },
            "repeatable": { "type": "boolean", "nullable": false },
            "is_dangerous": { "type": "boolean", "nullable": false },
            "context": { "type": "object", "nullable": true },
            "observed_at": { "type": "string", "nullable": false },
            "created_at": { "type": "string", "nullable": true },
            "couchdb_doc_id": { "type": "string", "nullable": true },
            "couchdb_doc_rev": { "type": "string", "nullable": true },
            "schema_version": { "type": "string", "nullable": true }
        }
    }'::jsonb,
    'Initial published observation document schema matching ActionObservation.',
    TIMESTAMPTZ '2026-12-19T00:00:00Z',
    TIMESTAMPTZ '2026-12-19T00:00:00Z'
) ON CONFLICT (doc_type, schema_version) DO NOTHING;
