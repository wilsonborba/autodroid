-- AutoDroid v2 queue, sign-in takeover, durable decisions, and recovery schema (SQLite)
-- Migration 004: extends tables from 001_initial_schema.sql and adds queue_control singleton.

CREATE TABLE IF NOT EXISTS queue_control (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    is_stopped INTEGER NOT NULL DEFAULT 0,
    stopped_reason TEXT NULL,
    stopped_at TEXT NULL,
    stopped_by_user_uuid_id TEXT NULL,
    default_decision_wait_seconds INTEGER NOT NULL DEFAULT 900,
    updated_at TEXT NOT NULL
);

INSERT OR IGNORE INTO queue_control (
    id,
    is_stopped,
    stopped_reason,
    stopped_at,
    stopped_by_user_uuid_id,
    default_decision_wait_seconds,
    updated_at
) VALUES (
    1,
    0,
    NULL,
    NULL,
    NULL,
    900,
    strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
);

ALTER TABLE runs ADD COLUMN target_device_ids_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE runs ADD COLUMN target_group_ids_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE runs ADD COLUMN allocation_mode TEXT NOT NULL DEFAULT 'auto';
ALTER TABLE runs ADD COLUMN auto_continue_after_disconnect INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN account_check_json TEXT NULL;
ALTER TABLE runs ADD COLUMN pause_reason TEXT NULL;
ALTER TABLE runs ADD COLUMN pause_requested INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN reserved_device_id TEXT NULL REFERENCES devices(id) ON DELETE SET NULL;
ALTER TABLE runs ADD COLUMN reservation_expires_at TEXT NULL;
ALTER TABLE runs ADD COLUMN current_app TEXT NULL;
ALTER TABLE runs ADD COLUMN current_child_flow_id TEXT NULL;
ALTER TABLE runs ADD COLUMN current_step_order INTEGER NULL;
ALTER TABLE runs ADD COLUMN planner_version TEXT NULL;
ALTER TABLE runs ADD COLUMN scorer_version TEXT NULL;
ALTER TABLE runs ADD COLUMN claimed_by_worker TEXT NULL;
ALTER TABLE runs ADD COLUMN claimed_at TEXT NULL;
ALTER TABLE runs ADD COLUMN heartbeat_at TEXT NULL;
ALTER TABLE runs ADD COLUMN last_observed_screen_json TEXT NULL;
ALTER TABLE runs ADD COLUMN decision_wait_seconds INTEGER NULL;

ALTER TABLE run_steps ADD COLUMN intent_json TEXT NULL;
ALTER TABLE run_steps ADD COLUMN outcome_kind TEXT NULL;
ALTER TABLE run_steps ADD COLUMN repeatable INTEGER NOT NULL DEFAULT 0;
ALTER TABLE run_steps ADD COLUMN duration_ms INTEGER NULL;
ALTER TABLE run_steps ADD COLUMN device_id TEXT NULL REFERENCES devices(id) ON DELETE SET NULL;
ALTER TABLE run_steps ADD COLUMN observed_screen_json TEXT NULL;

ALTER TABLE pending_decisions ADD COLUMN target_context_json TEXT NULL;
ALTER TABLE pending_decisions ADD COLUMN applied_at TEXT NULL;
ALTER TABLE pending_decisions ADD COLUMN wait_seconds INTEGER NULL;
ALTER TABLE pending_decisions ADD COLUMN pause_notice_json TEXT NULL;
ALTER TABLE pending_decisions ADD COLUMN answer_note TEXT NULL;

CREATE INDEX IF NOT EXISTS idx_runs_status_priority_created ON runs(status, priority DESC, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_runs_reserved_device_id ON runs(reserved_device_id);
CREATE INDEX IF NOT EXISTS idx_runs_claimed_by_worker ON runs(claimed_by_worker);
CREATE INDEX IF NOT EXISTS idx_runs_reservation_expires ON runs(reservation_expires_at);
CREATE INDEX IF NOT EXISTS idx_pending_decisions_status_expires ON pending_decisions(status, expires_at);
