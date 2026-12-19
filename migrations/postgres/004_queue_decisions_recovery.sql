-- AutoDroid v2 queue, sign-in takeover, durable decisions, and recovery schema (PostgreSQL)
-- Migration 004: extends tables from 001_initial_schema.sql and adds queue_control singleton.

CREATE TABLE IF NOT EXISTS queue_control (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    is_stopped BOOLEAN NOT NULL DEFAULT FALSE,
    stopped_reason TEXT NULL,
    stopped_at TIMESTAMPTZ NULL,
    stopped_by_user_uuid_id TEXT NULL,
    default_decision_wait_seconds INTEGER NOT NULL DEFAULT 900,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

INSERT INTO queue_control (
    id,
    is_stopped,
    stopped_reason,
    stopped_at,
    stopped_by_user_uuid_id,
    default_decision_wait_seconds,
    updated_at
) VALUES (
    1,
    FALSE,
    NULL,
    NULL,
    NULL,
    900,
    NOW()
) ON CONFLICT (id) DO NOTHING;

ALTER TABLE runs ADD COLUMN IF NOT EXISTS target_device_ids_json JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS target_group_ids_json JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS allocation_mode TEXT NOT NULL DEFAULT 'auto';
ALTER TABLE runs ADD COLUMN IF NOT EXISTS auto_continue_after_disconnect BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS account_check_json JSONB NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS pause_reason TEXT NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS pause_requested BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS reserved_device_id TEXT NULL REFERENCES devices(id) ON DELETE SET NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS reservation_expires_at TIMESTAMPTZ NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS current_app TEXT NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS current_child_flow_id TEXT NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS current_step_order INTEGER NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS planner_version TEXT NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS scorer_version TEXT NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS claimed_by_worker TEXT NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS claimed_at TIMESTAMPTZ NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS heartbeat_at TIMESTAMPTZ NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS last_observed_screen_json JSONB NULL;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS decision_wait_seconds INTEGER NULL;

ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS intent_json JSONB NULL;
ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS outcome_kind TEXT NULL;
ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS repeatable BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS duration_ms BIGINT NULL;
ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS device_id TEXT NULL REFERENCES devices(id) ON DELETE SET NULL;
ALTER TABLE run_steps ADD COLUMN IF NOT EXISTS observed_screen_json JSONB NULL;

ALTER TABLE pending_decisions ADD COLUMN IF NOT EXISTS target_context_json JSONB NULL;
ALTER TABLE pending_decisions ADD COLUMN IF NOT EXISTS applied_at TIMESTAMPTZ NULL;
ALTER TABLE pending_decisions ADD COLUMN IF NOT EXISTS wait_seconds INTEGER NULL;
ALTER TABLE pending_decisions ADD COLUMN IF NOT EXISTS pause_notice_json JSONB NULL;
ALTER TABLE pending_decisions ADD COLUMN IF NOT EXISTS answer_note TEXT NULL;

CREATE INDEX IF NOT EXISTS idx_runs_status_priority_created ON runs(status, priority DESC, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_runs_reserved_device_id ON runs(reserved_device_id);
CREATE INDEX IF NOT EXISTS idx_runs_claimed_by_worker ON runs(claimed_by_worker);
CREATE INDEX IF NOT EXISTS idx_runs_reservation_expires ON runs(reservation_expires_at);
CREATE INDEX IF NOT EXISTS idx_pending_decisions_status_expires ON pending_decisions(status, expires_at);
