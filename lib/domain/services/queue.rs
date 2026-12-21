mod external;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use petgraph::algo::astar;
use petgraph::graph::{DiGraph, NodeIndex};
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::postgres::PgRow;
use sqlx::sqlite::SqliteRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Sqlite, SqlitePool};
use thiserror::Error;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::core::logs::{self, Redactor};
use crate::dal::DbPool;
use crate::dal::local::adb::AdbAction;
use crate::domain::models::device::DeviceActionRequest;
use crate::domain::models::flow::ScreenSnapshot;
use crate::domain::models::queue::{
    AccountCheckSpec, AllocationMode, AnswerDecisionRequest, AnswerDecisionResult,
    CreateDecisionRequest, CreateInputSetRequest, DEFAULT_RUN_PRIORITY, DecisionOption,
    FeedbackSubmission, InputSet, ListDecisionsQuery, ListInputSetsQuery, ListRunsQuery,
    MAX_DECISION_WAIT_SECONDS, PauseNotice, PauseRunRequest, PendingDecision, QueueControlState,
    QueueStatusOverview, RecordStepIntentRequest, RecordStepOutcomeRequest, RestoreStep,
    ResumeContextPlan, ResumeRunRequest, ResumeRunResult, ResumeTargetStatus, Run, RunDetail,
    RunEvent, RunProgress, RunStatus, RunStep, StepOutcomeKind, SubmitFeedbackRequest,
    SubmitRunRequest, UpdateInputSetRequest,
};
use crate::domain::services::devices::{
    DeviceService, browser_origin, browser_replay_allowed, is_browser,
};
use crate::domain::services::recording::{
    RecordingService, compute_screen_fingerprint, match_screen, parse_elements_from_xml,
};

const MAX_FEEDBACK_CATEGORY_LEN: usize = 64;
const MAX_FEEDBACK_COMMENT_LEN: usize = 2000;
const MAX_FEEDBACK_LABELS: usize = 10;
const MAX_FEEDBACK_LABEL_LEN: usize = 48;
const MAX_FEEDBACK_CONTEXT_BYTES: usize = 8192;
const MAX_FEEDBACK_CONTEXT_DEPTH: usize = 5;

const ALLOWED_FEEDBACK_CATEGORIES: [&str; 6] = [
    "decision_quality",
    "bug",
    "ux",
    "flow_issue",
    "false_positive",
    "general",
];

#[derive(Debug, Error)]
pub enum QueueError {
    #[error("{code}: {message}")]
    BadRequest {
        code: &'static str,
        message: String,
        details: Option<Value>,
    },
    #[error("{code}: {message}")]
    Unprocessable {
        code: &'static str,
        message: String,
        details: Option<Value>,
    },
    #[error("{code}: {message}")]
    NotFound { code: &'static str, message: String },
    #[error("{code}: {message}")]
    Conflict {
        code: &'static str,
        message: String,
        details: Option<Value>,
    },
    #[error("database_error: {0}")]
    Database(String),
}

impl QueueError {
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::BadRequest {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn unprocessable(
        code: &'static str,
        message: impl Into<String>,
        details: Option<Value>,
    ) -> Self {
        Self::Unprocessable {
            code,
            message: message.into(),
            details,
        }
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::NotFound {
            code,
            message: message.into(),
        }
    }

    pub fn conflict(
        code: &'static str,
        message: impl Into<String>,
        details: Option<Value>,
    ) -> Self {
        Self::Conflict {
            code,
            message: message.into(),
            details,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest { code, .. }
            | Self::Unprocessable { code, .. }
            | Self::NotFound { code, .. }
            | Self::Conflict { code, .. } => code,
            Self::Database(_) => "database_error",
        }
    }
}

impl From<sqlx::Error> for QueueError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err.to_string())
    }
}

fn now_utc() -> DateTime<Utc> {
    Utc::now()
}

fn fmt_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_ts(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn parse_json_or_default(raw: &str, fallback: Value) -> Value {
    serde_json::from_str(raw).unwrap_or(fallback)
}

fn parse_string_vec(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

fn parse_string_vec_val(val: &Value) -> Vec<String> {
    serde_json::from_value::<Vec<String>>(val.clone()).unwrap_or_default()
}

fn parse_decision_options(raw: &str) -> Vec<DecisionOption> {
    serde_json::from_str::<Vec<DecisionOption>>(raw).unwrap_or_default()
}

fn parse_decision_options_val(val: &Value) -> Vec<DecisionOption> {
    serde_json::from_value::<Vec<DecisionOption>>(val.clone()).unwrap_or_default()
}

fn run_select_cols_sqlite() -> &'static str {
    "id, is_external, metadata_json, user_uuid_id, flow_id, input_set_id, device_id, device_group_id, \
     target_device_ids_json, target_group_ids_json, allocation_mode, status, \
     priority, trigger_source, input_payload_json, result_json, error_code, \
     error_message, auto_continue_after_disconnect, account_check_json, \
     pause_reason, pause_requested, reserved_device_id, reservation_expires_at, \
     current_app, current_child_flow_id, current_step_order, planner_version, \
     scorer_version, claimed_by_worker, claimed_at, heartbeat_at, \
     last_observed_screen_json, decision_wait_seconds, scheduled_for, \
     started_at, finished_at, created_at, updated_at"
}

fn run_from_sqlite_row(row: &SqliteRow) -> Result<Run, QueueError> {
    let status_str: String = row.try_get("status")?;
    let status = RunStatus::from_str(&status_str).unwrap_or(RunStatus::Failed);
    let alloc_str: String = row.try_get("allocation_mode")?;
    let allocation_mode = AllocationMode::from_str(&alloc_str).unwrap_or(AllocationMode::Auto);
    let target_devices_raw: String = row.try_get("target_device_ids_json")?;
    let target_groups_raw: String = row.try_get("target_group_ids_json")?;
    let input_raw: String = row.try_get("input_payload_json")?;
    let result_raw: Option<String> = row.try_get("result_json")?;
    let account_check_raw: Option<String> = row.try_get("account_check_json")?;
    let last_screen_raw: Option<String> = row.try_get("last_observed_screen_json")?;
    let auto_continue: i64 = row.try_get("auto_continue_after_disconnect")?;
    let pause_requested: i64 = row.try_get("pause_requested")?;

    Ok(Run {
        is_external: row.try_get("is_external")?,
        metadata: row
            .try_get::<Option<sqlx::types::Json<Value>>, _>("metadata_json")?
            .map(|v| v.0),
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        flow_id: row.try_get("flow_id")?,
        input_set_id: row.try_get("input_set_id")?,
        device_id: row.try_get("device_id")?,
        device_group_id: row.try_get("device_group_id")?,
        target_device_ids: parse_string_vec(&target_devices_raw),
        target_group_ids: parse_string_vec(&target_groups_raw),
        allocation_mode,
        status,
        priority: row.try_get("priority")?,
        trigger_source: row.try_get("trigger_source")?,
        input_payload: parse_json_or_default(&input_raw, json!({})),
        result: result_raw.and_then(|s| serde_json::from_str(&s).ok()),
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
        auto_continue_after_disconnect: auto_continue != 0,
        account_check: account_check_raw.and_then(|s| serde_json::from_str(&s).ok()),
        pause_reason: row.try_get("pause_reason")?,
        pause_requested: pause_requested != 0,
        reserved_device_id: row.try_get("reserved_device_id")?,
        reservation_expires_at: row.try_get("reservation_expires_at")?,
        current_app: row.try_get("current_app")?,
        current_child_flow_id: row.try_get("current_child_flow_id")?,
        current_step_order: row.try_get("current_step_order")?,
        planner_version: row.try_get("planner_version")?,
        scorer_version: row.try_get("scorer_version")?,
        claimed_by_worker: row.try_get("claimed_by_worker")?,
        claimed_at: row.try_get("claimed_at")?,
        heartbeat_at: row.try_get("heartbeat_at")?,
        last_observed_screen: last_screen_raw.and_then(|s| serde_json::from_str(&s).ok()),
        decision_wait_seconds: row.try_get("decision_wait_seconds")?,
        scheduled_for: row.try_get("scheduled_for")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn run_from_pg_row(row: &PgRow) -> Result<Run, QueueError> {
    let status_str: String = row.try_get("status")?;
    let status = RunStatus::from_str(&status_str).unwrap_or(RunStatus::Failed);
    let alloc_str: String = row.try_get("allocation_mode")?;
    let allocation_mode = AllocationMode::from_str(&alloc_str).unwrap_or(AllocationMode::Auto);
    let target_devices_val: Value = row.try_get("target_device_ids_json")?;
    let target_groups_val: Value = row.try_get("target_group_ids_json")?;
    let input_val: Value = row.try_get("input_payload_json")?;
    let result_val: Option<Value> = row.try_get("result_json")?;
    let account_check_val: Option<Value> = row.try_get("account_check_json")?;
    let last_screen_val: Option<Value> = row.try_get("last_observed_screen_json")?;
    let scheduled_for: Option<DateTime<Utc>> = row.try_get("scheduled_for")?;
    let started_at: Option<DateTime<Utc>> = row.try_get("started_at")?;
    let finished_at: Option<DateTime<Utc>> = row.try_get("finished_at")?;
    let claimed_at: Option<DateTime<Utc>> = row.try_get("claimed_at")?;
    let heartbeat_at: Option<DateTime<Utc>> = row.try_get("heartbeat_at")?;
    let res_expires: Option<DateTime<Utc>> = row.try_get("reservation_expires_at")?;
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;

    Ok(Run {
        is_external: row.try_get("is_external")?,
        metadata: row
            .try_get::<Option<sqlx::types::Json<Value>>, _>("metadata_json")?
            .map(|v| v.0),
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        flow_id: row.try_get("flow_id")?,
        input_set_id: row.try_get("input_set_id")?,
        device_id: row.try_get("device_id")?,
        device_group_id: row.try_get("device_group_id")?,
        target_device_ids: parse_string_vec_val(&target_devices_val),
        target_group_ids: parse_string_vec_val(&target_groups_val),
        allocation_mode,
        status,
        priority: row.try_get::<i32, _>("priority")? as i64,
        trigger_source: row.try_get("trigger_source")?,
        input_payload: input_val,
        result: result_val,
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
        auto_continue_after_disconnect: row.try_get("auto_continue_after_disconnect")?,
        account_check: account_check_val.and_then(|v| serde_json::from_value(v).ok()),
        pause_reason: row.try_get("pause_reason")?,
        pause_requested: row.try_get("pause_requested")?,
        reserved_device_id: row.try_get("reserved_device_id")?,
        reservation_expires_at: res_expires.map(fmt_ts),
        current_app: row.try_get("current_app")?,
        current_child_flow_id: row.try_get("current_child_flow_id")?,
        current_step_order: row
            .try_get::<Option<i32>, _>("current_step_order")?
            .map(i64::from),
        planner_version: row.try_get("planner_version")?,
        scorer_version: row.try_get("scorer_version")?,
        claimed_by_worker: row.try_get("claimed_by_worker")?,
        claimed_at: claimed_at.map(fmt_ts),
        heartbeat_at: heartbeat_at.map(fmt_ts),
        last_observed_screen: last_screen_val,
        decision_wait_seconds: row
            .try_get::<Option<i32>, _>("decision_wait_seconds")?
            .map(i64::from),
        scheduled_for: scheduled_for.map(fmt_ts),
        started_at: started_at.map(fmt_ts),
        finished_at: finished_at.map(fmt_ts),
        created_at: fmt_ts(created_at),
        updated_at: fmt_ts(updated_at),
    })
}

fn step_from_sqlite_row(row: &SqliteRow) -> Result<RunStep, QueueError> {
    let observed_raw: Option<String> = row.try_get("observed_screen_json")?;
    let repeatable: i64 = row.try_get("repeatable")?;

    let intent: Option<Value> = row
        .try_get::<Option<sqlx::types::Json<Value>>, _>("intent_json")?
        .map(|v| v.0);
    let output: Option<Value> = row
        .try_get::<Option<sqlx::types::Json<Value>>, _>("output_json")?
        .map(|v| v.0);
    Ok(RunStep {
        telemetry: external::step_fields(intent.as_ref(), output.as_ref()),
        id: row.try_get("id")?,
        run_id: row.try_get("run_id")?,
        flow_step_id: row.try_get("flow_step_id")?,
        step_order: row.try_get("step_order")?,
        step_name: row.try_get("step_name")?,
        status: row.try_get("status")?,
        attempt: row.try_get("attempt")?,
        screen_id: row.try_get("screen_id")?,
        intent,
        output,
        outcome_kind: row.try_get("outcome_kind")?,
        repeatable: repeatable != 0,
        duration_ms: row.try_get("duration_ms")?,
        device_id: row.try_get("device_id")?,
        observed_screen: observed_raw.and_then(|s| serde_json::from_str(&s).ok()),
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn step_from_pg_row(row: &PgRow) -> Result<RunStep, QueueError> {
    let started_at: Option<DateTime<Utc>> = row.try_get("started_at")?;
    let finished_at: Option<DateTime<Utc>> = row.try_get("finished_at")?;
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;

    let intent: Option<Value> = row
        .try_get::<Option<sqlx::types::Json<Value>>, _>("intent_json")?
        .map(|v| v.0);
    let output: Option<Value> = row
        .try_get::<Option<sqlx::types::Json<Value>>, _>("output_json")?
        .map(|v| v.0);
    Ok(RunStep {
        telemetry: external::step_fields(intent.as_ref(), output.as_ref()),
        id: row.try_get("id")?,
        run_id: row.try_get("run_id")?,
        flow_step_id: row.try_get("flow_step_id")?,
        step_order: row.try_get::<i32, _>("step_order")? as i64,
        step_name: row.try_get("step_name")?,
        status: row.try_get("status")?,
        attempt: row.try_get::<i32, _>("attempt")? as i64,
        screen_id: row.try_get("screen_id")?,
        intent,
        output,
        outcome_kind: row.try_get("outcome_kind")?,
        repeatable: row.try_get("repeatable")?,
        duration_ms: row.try_get("duration_ms")?,
        device_id: row.try_get("device_id")?,
        observed_screen: row.try_get("observed_screen_json")?,
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
        started_at: started_at.map(fmt_ts),
        finished_at: finished_at.map(fmt_ts),
        created_at: fmt_ts(created_at),
        updated_at: fmt_ts(updated_at),
    })
}

fn event_from_sqlite_row(row: &SqliteRow) -> Result<RunEvent, QueueError> {
    let payload_raw: String = row.try_get("payload_json")?;
    Ok(RunEvent {
        id: row.try_get("id")?,
        run_id: row.try_get("run_id")?,
        run_step_id: row.try_get("run_step_id")?,
        event_type: row.try_get("event_type")?,
        severity: row.try_get("severity")?,
        message: row.try_get("message")?,
        payload: parse_json_or_default(&payload_raw, json!({})),
        created_at: row.try_get("created_at")?,
    })
}

fn event_from_pg_row(row: &PgRow) -> Result<RunEvent, QueueError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    Ok(RunEvent {
        id: row.try_get("id")?,
        run_id: row.try_get("run_id")?,
        run_step_id: row.try_get("run_step_id")?,
        event_type: row.try_get("event_type")?,
        severity: row.try_get("severity")?,
        message: row.try_get("message")?,
        payload: row.try_get("payload_json")?,
        created_at: fmt_ts(created_at),
    })
}

fn decision_from_sqlite_row(row: &SqliteRow) -> Result<PendingDecision, QueueError> {
    let options_raw: String = row.try_get("options_json")?;
    let resolution_raw: Option<String> = row.try_get("resolution_payload_json")?;
    let context_raw: Option<String> = row.try_get("target_context_json")?;
    let notice_raw: Option<String> = row.try_get("pause_notice_json")?;

    Ok(PendingDecision {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        run_id: row.try_get("run_id")?,
        run_step_id: row.try_get("run_step_id")?,
        decision_type: row.try_get("decision_type")?,
        question: row.try_get("prompt")?,
        options: parse_decision_options(&options_raw),
        status: row.try_get("status")?,
        selected_option: row.try_get("selected_option")?,
        resolution_payload: resolution_raw.and_then(|s| serde_json::from_str(&s).ok()),
        resolved_by_user_uuid_id: row.try_get("resolved_by_user_uuid_id")?,
        answer_note: row.try_get("answer_note")?,
        target_context: context_raw.and_then(|s| serde_json::from_str(&s).ok()),
        wait_seconds: row.try_get("wait_seconds")?,
        expires_at: row.try_get("expires_at")?,
        resolved_at: row.try_get("resolved_at")?,
        applied_at: row.try_get("applied_at")?,
        pause_notice: notice_raw.and_then(|s| serde_json::from_str(&s).ok()),
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn decision_from_pg_row(row: &PgRow) -> Result<PendingDecision, QueueError> {
    let options_val: Value = row.try_get("options_json")?;
    let notice_val: Option<Value> = row.try_get("pause_notice_json")?;
    let expires_at: Option<DateTime<Utc>> = row.try_get("expires_at")?;
    let resolved_at: Option<DateTime<Utc>> = row.try_get("resolved_at")?;
    let applied_at: Option<DateTime<Utc>> = row.try_get("applied_at")?;
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;

    Ok(PendingDecision {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        run_id: row.try_get("run_id")?,
        run_step_id: row.try_get("run_step_id")?,
        decision_type: row.try_get("decision_type")?,
        question: row.try_get("prompt")?,
        options: parse_decision_options_val(&options_val),
        status: row.try_get("status")?,
        selected_option: row.try_get("selected_option")?,
        resolution_payload: row.try_get("resolution_payload_json")?,
        resolved_by_user_uuid_id: row.try_get("resolved_by_user_uuid_id")?,
        answer_note: row.try_get("answer_note")?,
        target_context: row.try_get("target_context_json")?,
        wait_seconds: row
            .try_get::<Option<i32>, _>("wait_seconds")?
            .map(i64::from),
        expires_at: expires_at.map(fmt_ts),
        resolved_at: resolved_at.map(fmt_ts),
        applied_at: applied_at.map(fmt_ts),
        pause_notice: notice_val.and_then(|v| serde_json::from_value(v).ok()),
        created_at: fmt_ts(created_at),
        updated_at: fmt_ts(updated_at),
    })
}

fn input_set_from_sqlite_row(row: &SqliteRow) -> Result<InputSet, QueueError> {
    let values_raw: String = row.try_get("values_json")?;
    Ok(InputSet {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        flow_id: row.try_get("flow_id")?,
        name: row.try_get("name")?,
        values: parse_json_or_default(&values_raw, json!({})),
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn input_set_from_pg_row(row: &PgRow) -> Result<InputSet, QueueError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    Ok(InputSet {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        flow_id: row.try_get("flow_id")?,
        name: row.try_get("name")?,
        values: row.try_get("values_json")?,
        created_at: fmt_ts(created_at),
        updated_at: fmt_ts(updated_at),
    })
}

fn is_run_eligible_for_device(
    run: &Run,
    device_id: &str,
    group_ids: &[String],
    now: DateTime<Utc>,
) -> bool {
    if run.status != RunStatus::Queued || run.claimed_by_worker.is_some() {
        return false;
    }
    if run.flow_id.is_some() && browser_origin(run.current_app.as_deref()) != is_browser(device_id)
    {
        return false;
    }
    if let Some(sched) = run.scheduled_for.as_deref()
        && let Some(sched_dt) = parse_ts(sched)
        && sched_dt > now
    {
        return false;
    }
    if let Some(target_device) = run.device_id.as_deref() {
        return target_device == device_id;
    }
    if !run.target_device_ids.is_empty() {
        return run.target_device_ids.iter().any(|d| d == device_id);
    }
    if let Some(target_group) = run.device_group_id.as_deref() {
        return group_ids.iter().any(|g| g == target_group);
    }
    if !run.target_group_ids.is_empty() {
        return run
            .target_group_ids
            .iter()
            .any(|tg| group_ids.iter().any(|dg| dg == tg));
    }
    true
}

fn normalize_ids(ids: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn value_is_present(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        // Explicit boolean false, 0, arrays, and objects are valid present values.
        Some(Value::Bool(_))
        | Some(Value::Number(_))
        | Some(Value::Array(_))
        | Some(Value::Object(_)) => true,
    }
}

fn value_matches_type(val: &Value, expected_type: &str) -> bool {
    match expected_type.to_ascii_lowercase().as_str() {
        "string" | "str" | "text" => val.is_string(),
        "boolean" | "bool" => val.is_boolean(),
        "integer" | "int" => val.as_i64().is_some() || val.as_u64().is_some(),
        "number" | "float" => val.is_number(),
        "array" | "list" => val.is_array(),
        "object" | "map" => val.is_object(),
        "any" => true,
        _ => true,
    }
}

fn json_depth(val: &Value) -> usize {
    match val {
        Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
        Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        _ => 0,
    }
}

fn is_private_feedback_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    const SENSITIVE_SUBSTRINGS: [&str; 22] = [
        "password",
        "passwd",
        "secret",
        "token",
        "email",
        "phone",
        "mobile",
        "ssn",
        "address",
        "card",
        "cvv",
        "otp",
        "pin",
        "cookie",
        "authorization",
        "api_key",
        "service_key",
        "user_input",
        "input_payload",
        "raw_value",
        "text_value",
        "typed_text",
    ];
    SENSITIVE_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

fn redact_pii_string(raw: &str, redactor: &Redactor) -> String {
    static EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").expect("valid email regex")
    });
    static PHONE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\+?\d[\d\s().-]{7,}\d").expect("valid phone regex"));

    let cleaned = redactor.clean(raw);
    let no_email = EMAIL_RE.replace_all(&cleaned, "[redacted]");
    PHONE_RE.replace_all(&no_email, "[redacted]").into_owned()
}

fn redact_feedback_value(
    val: &Value,
    redactor: &Redactor,
    redacted_fields: &mut Vec<String>,
    prefix: &str,
) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if is_private_feedback_key(k) {
                    redacted_fields.push(path);
                    out.insert(k.clone(), Value::String("[redacted]".to_owned()));
                } else {
                    out.insert(
                        k.clone(),
                        redact_feedback_value(v, redactor, redacted_fields, &path),
                    );
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let path = format!("{prefix}[{i}]");
                    redact_feedback_value(item, redactor, redacted_fields, &path)
                })
                .collect(),
        ),
        Value::String(s) => {
            let cleaned = redact_pii_string(s, redactor);
            if cleaned != *s && !prefix.is_empty() {
                redacted_fields.push(prefix.to_owned());
            }
            Value::String(cleaned)
        }
        other => other.clone(),
    }
}

fn collect_secret_values(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) if s.len() >= 3 => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                collect_secret_values(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_secret_values(v, out);
            }
        }
        _ => {}
    }
}

fn extract_screen_id(screen: Option<&Value>) -> Option<String> {
    let obj = screen?.as_object()?;
    for key in ["screen_id", "id", "fingerprint"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str())
            && !s.trim().is_empty()
        {
            return Some(s.to_owned());
        }
    }
    None
}

fn extract_package_name(screen: Option<&Value>) -> Option<String> {
    let obj = screen?.as_object()?;
    for key in ["package_name", "app", "current_app"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str())
            && !s.trim().is_empty()
        {
            return Some(s.to_owned());
        }
    }
    None
}

fn verify_account_condition(spec: &AccountCheckSpec, req: &ResumeRunRequest) -> Result<(), String> {
    let screen_obj = req.observed_screen.as_ref().and_then(|v| v.as_object());
    let ui_text = screen_obj
        .and_then(|m| m.get("ui_text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let obs_account = req.observed_account_id.as_deref().or_else(|| {
        screen_obj
            .and_then(|m| m.get("account_id"))
            .and_then(|v| v.as_str())
    });
    let obs_handle = req.observed_handle.as_deref().or_else(|| {
        screen_obj
            .and_then(|m| m.get("account_handle").or_else(|| m.get("handle")))
            .and_then(|v| v.as_str())
    });
    let obs_email_hash = req.observed_email_hash.as_deref().or_else(|| {
        screen_obj
            .and_then(|m| m.get("email_hash"))
            .and_then(|v| v.as_str())
    });
    let obs_screen_id = extract_screen_id(req.observed_screen.as_ref());

    if let Some(expected) = spec.expected_account_id.as_deref() {
        let matched =
            obs_account == Some(expected) || (!ui_text.is_empty() && ui_text.contains(expected));
        if !matched {
            return Err(format!(
                "expected account_id '{expected}' does not match observed account"
            ));
        }
    }
    if let Some(expected) = spec.expected_handle.as_deref() {
        let matched = obs_handle == Some(expected)
            || (!ui_text.is_empty()
                && ui_text
                    .to_ascii_lowercase()
                    .contains(&expected.to_ascii_lowercase()));
        if !matched {
            return Err(format!(
                "expected handle '{expected}' does not match observed handle"
            ));
        }
    }
    if let Some(expected) = spec.expected_email_hash.as_deref()
        && obs_email_hash != Some(expected)
    {
        return Err("expected account email hash does not match observed account".to_owned());
    }
    if let Some(expected) = spec.expected_screen_id.as_deref()
        && obs_screen_id.as_deref() != Some(expected)
    {
        return Err(format!(
            "expected screen_id '{expected}' does not match observed screen"
        ));
    }
    Ok(())
}

fn validate_wait_seconds(wait_seconds: i64) -> Result<i64, QueueError> {
    if !(1..=MAX_DECISION_WAIT_SECONDS).contains(&wait_seconds) {
        return Err(QueueError::bad_request(
            "invalid_decision_wait_seconds",
            format!(
                "default_decision_wait_seconds must be between 1 and {MAX_DECISION_WAIT_SECONDS}."
            ),
        ));
    }
    Ok(wait_seconds)
}

#[derive(Debug, Clone)]
struct FlowInputDef {
    input_key: String,
    input_type: String,
    is_required: bool,
    is_secret: bool,
    default_value: Option<Value>,
    branch_name: Option<String>,
}

fn branch_input_applies(
    branch_name: Option<&str>,
    flow_config: &Value,
    merged: &Map<String, Value>,
) -> bool {
    let Some(branch) = branch_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if let Some(active) = merged.get("active_branches").and_then(Value::as_array) {
        return active.iter().any(|v| v.as_str() == Some(branch));
    }
    if let Some(branches) = flow_config.get("branches").and_then(Value::as_array) {
        for b in branches {
            if b.get("name").and_then(Value::as_str) == Some(branch)
                && let Some(when_obj) = b.get("when").and_then(Value::as_object)
            {
                return when_obj
                    .iter()
                    .all(|(k, expected)| merged.get(k).is_some_and(|actual| actual == expected));
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
struct TransitionEdge {
    from_screen_id: String,
    to_screen_id: String,
    action_type: String,
    selector: Value,
}

fn find_graph_restore_path(
    transitions: &[TransitionEdge],
    start_screen: &str,
    target_screen: &str,
) -> Option<Vec<RestoreStep>> {
    if start_screen == target_screen {
        return Some(Vec::new());
    }

    let mut graph: DiGraph<String, &TransitionEdge> = DiGraph::new();
    let mut nodes: HashMap<String, NodeIndex> = HashMap::new();

    for edge in transitions {
        let from_idx = *nodes
            .entry(edge.from_screen_id.clone())
            .or_insert_with(|| graph.add_node(edge.from_screen_id.clone()));
        let to_idx = *nodes
            .entry(edge.to_screen_id.clone())
            .or_insert_with(|| graph.add_node(edge.to_screen_id.clone()));
        graph.add_edge(from_idx, to_idx, edge);
    }

    let start_idx = *nodes.get(start_screen)?;
    let target_idx = *nodes.get(target_screen)?;

    let (_, path) = astar(
        &graph,
        start_idx,
        |n| n == target_idx,
        |_| 1usize,
        |_| 0usize,
    )?;
    let mut steps = Vec::new();
    for pair in path.windows(2) {
        if let Some(edge_ref) = graph.find_edge(pair[0], pair[1]) {
            let edge = graph[edge_ref];
            steps.push(RestoreStep {
                source: "graph".to_owned(),
                action_type: edge.action_type.clone(),
                selector: edge.selector.clone(),
                from_screen_id: Some(edge.from_screen_id.clone()),
                to_screen_id: Some(edge.to_screen_id.clone()),
                repeatable: true,
            });
        }
    }
    Some(steps)
}

fn validate_merged_inputs(
    defs: &[FlowInputDef],
    flow_config: &Value,
    merged: &mut Map<String, Value>,
) -> Result<(), QueueError> {
    let mut missing_inputs = Vec::new();
    let mut type_errors = Vec::new();

    // Apply explicit flow_input defaults only when caller did not provide the key.
    for def in defs {
        if !branch_input_applies(def.branch_name.as_deref(), flow_config, merged) {
            continue;
        }
        if !merged.contains_key(&def.input_key)
            && let Some(default_val) = &def.default_value
        {
            merged.insert(def.input_key.clone(), default_val.clone());
        }
    }

    // Validate defined inputs (required and types). Explicit `false` is valid.
    for def in defs {
        if !branch_input_applies(def.branch_name.as_deref(), flow_config, merged) {
            continue;
        }
        let value = merged.get(&def.input_key);
        if def.is_required && !value_is_present(value) {
            missing_inputs.push(def.input_key.clone());
            continue;
        }
        if let Some(v) = value
            && !v.is_null()
            && !value_matches_type(v, &def.input_type)
        {
            type_errors.push(json!({
                "input_key": def.input_key,
                "expected_type": def.input_type,
            }));
        }
    }

    // Validate known-branch required inputs declared in saved_flows.config_json.
    if let Some(branches) = flow_config.get("branches").and_then(|v| v.as_array()) {
        for branch in branches {
            let Some(when_obj) = branch.get("when").and_then(|v| v.as_object()) else {
                continue;
            };
            let matches = when_obj
                .iter()
                .all(|(k, expected)| merged.get(k).is_some_and(|actual| actual == expected));
            if matches
                && let Some(req_keys) = branch.get("required_inputs").and_then(|v| v.as_array())
            {
                for key_val in req_keys {
                    if let Some(key) = key_val.as_str()
                        && !value_is_present(merged.get(key))
                        && !missing_inputs.iter().any(|existing| existing == key)
                    {
                        missing_inputs.push(key.to_owned());
                    }
                }
            }
        }
    }

    if !missing_inputs.is_empty() || !type_errors.is_empty() {
        return Err(QueueError::unprocessable(
            "invalid_run_inputs",
            "Run inputs failed pre-device validation.",
            Some(json!({
                "missing_inputs": missing_inputs,
                "type_errors": type_errors,
            })),
        ));
    }

    Ok(())
}

#[derive(Clone)]
pub struct QueueService {
    db: DbPool,
    redactor: Redactor,
    devices: Option<DeviceService>,
    event_tx: Option<broadcast::Sender<Value>>,
}

impl QueueService {
    pub fn new(db: DbPool) -> Self {
        Self {
            db,
            redactor: Redactor::default(),
            devices: None,
            event_tx: None,
        }
    }

    pub fn with_redactor(db: DbPool, redactor: Redactor) -> Self {
        Self {
            db,
            redactor,
            devices: None,
            event_tx: None,
        }
    }

    pub fn with_devices(mut self, devices: DeviceService) -> Self {
        self.devices = Some(devices);
        self
    }

    pub fn with_events(mut self, event_tx: broadcast::Sender<Value>) -> Self {
        self.event_tx = Some(event_tx);
        self
    }

    pub fn db(&self) -> &DbPool {
        &self.db
    }

    // -------------------------------------------------------------------------
    // Queue control
    // -------------------------------------------------------------------------

    pub async fn get_queue_control(&self) -> Result<QueueControlState, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query(
                    "SELECT is_stopped, stopped_reason, stopped_at, stopped_by_user_uuid_id, \
                     default_decision_wait_seconds, updated_at FROM queue_control WHERE id = 1",
                )
                .fetch_one(pool)
                .await?;
                Ok(QueueControlState {
                    is_stopped: row.try_get::<i64, _>("is_stopped")? != 0,
                    stopped_reason: row.try_get("stopped_reason")?,
                    stopped_at: row.try_get("stopped_at")?,
                    stopped_by_user_uuid_id: row.try_get("stopped_by_user_uuid_id")?,
                    default_decision_wait_seconds: row.try_get("default_decision_wait_seconds")?,
                    updated_at: row.try_get("updated_at")?,
                })
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query(
                    "SELECT is_stopped, stopped_reason, stopped_at, stopped_by_user_uuid_id, \
                     default_decision_wait_seconds, updated_at FROM queue_control WHERE id = 1",
                )
                .fetch_one(pool)
                .await?;
                let stopped_at: Option<DateTime<Utc>> = row.try_get("stopped_at")?;
                let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
                Ok(QueueControlState {
                    is_stopped: row.try_get("is_stopped")?,
                    stopped_reason: row.try_get("stopped_reason")?,
                    stopped_at: stopped_at.map(fmt_ts),
                    stopped_by_user_uuid_id: row.try_get("stopped_by_user_uuid_id")?,
                    default_decision_wait_seconds: row
                        .try_get::<i32, _>("default_decision_wait_seconds")?
                        as i64,
                    updated_at: fmt_ts(updated_at),
                })
            }
        }
    }

    pub async fn get_queue_status(&self) -> Result<QueueStatusOverview, QueueError> {
        let control = self.get_queue_control().await?;
        let mut counts = BTreeMap::new();
        let mut total_runs = 0i64;
        let pending_decisions: i64;

        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query("SELECT status, COUNT(*) as cnt FROM runs WHERE NOT is_external GROUP BY status")
                    .fetch_all(pool)
                    .await?;
                for row in rows {
                    let status: String = row.try_get("status")?;
                    let cnt: i64 = row.try_get("cnt")?;
                    total_runs += cnt;
                    counts.insert(status, cnt);
                }
                pending_decisions = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pending_decisions WHERE status = 'pending'",
                )
                .fetch_one(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query("SELECT status, COUNT(*) as cnt FROM runs WHERE NOT is_external GROUP BY status")
                    .fetch_all(pool)
                    .await?;
                for row in rows {
                    let status: String = row.try_get("status")?;
                    let cnt: i64 = row.try_get("cnt")?;
                    total_runs += cnt;
                    counts.insert(status, cnt);
                }
                pending_decisions = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pending_decisions WHERE status = 'pending'",
                )
                .fetch_one(pool)
                .await?;
            }
        }

        Ok(QueueStatusOverview {
            control,
            counts,
            total_runs,
            pending_decisions,
        })
    }

    pub async fn stop_queue(
        &self,
        reason: Option<String>,
        user_uuid_id: Option<String>,
    ) -> Result<QueueControlState, QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);
        let safe_reason = reason
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE queue_control SET is_stopped = 1, stopped_reason = ?, \
                     stopped_at = ?, stopped_by_user_uuid_id = ?, updated_at = ? WHERE id = 1",
                )
                .bind(safe_reason)
                .bind(&now_s)
                .bind(user_uuid_id)
                .bind(&now_s)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE queue_control SET is_stopped = TRUE, stopped_reason = $1, \
                     stopped_at = $2, stopped_by_user_uuid_id = $3, updated_at = $4 WHERE id = 1",
                )
                .bind(safe_reason)
                .bind(now)
                .bind(user_uuid_id)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.get_queue_control().await
    }

    pub async fn resume_queue(&self) -> Result<QueueControlState, QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE queue_control SET is_stopped = 0, stopped_reason = NULL, \
                     stopped_at = NULL, stopped_by_user_uuid_id = NULL, updated_at = ? WHERE id = 1",
                )
                .bind(&now_s)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE queue_control SET is_stopped = FALSE, stopped_reason = NULL, \
                     stopped_at = NULL, stopped_by_user_uuid_id = NULL, updated_at = $1 WHERE id = 1",
                )
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.get_queue_control().await
    }

    pub async fn update_queue_settings(
        &self,
        default_decision_wait_seconds: i64,
    ) -> Result<QueueControlState, QueueError> {
        let wait = validate_wait_seconds(default_decision_wait_seconds)?;
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE queue_control SET default_decision_wait_seconds = ?, updated_at = ? WHERE id = 1",
                )
                .bind(wait)
                .bind(&now_s)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE queue_control SET default_decision_wait_seconds = $1, updated_at = $2 WHERE id = 1",
                )
                .bind(wait as i32)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.get_queue_control().await
    }

    // -------------------------------------------------------------------------
    // Run submission & pre-device input validation
    // -------------------------------------------------------------------------

    pub async fn submit_run(
        &self,
        req: SubmitRunRequest,
        user_uuid_id: Option<String>,
    ) -> Result<Run, QueueError> {
        if let Some(wait) = req.decision_wait_seconds {
            validate_wait_seconds(wait)?;
        }

        let scheduled_dt = if let Some(ref raw) = req.scheduled_for {
            Some(parse_ts(raw).ok_or_else(|| {
                QueueError::bad_request(
                    "invalid_scheduled_for",
                    "scheduled_for must be a valid RFC 3339 timestamp.",
                )
            })?)
        } else {
            None
        };

        if req.input_set_id.is_some() && req.flow_id.is_none() {
            return Err(QueueError::bad_request(
                "flow_id_required_for_input_set",
                "flow_id is required when input_set_id is provided.",
            ));
        }

        let mut merged_inputs = Map::new();
        let mut flow_app: Option<String> = None;

        if let Some(ref flow_id) = req.flow_id {
            let (package_name, flow_config) = self.load_flow_meta(flow_id).await?;
            flow_app = Some(package_name);

            // Explicit input_set_id only; never silently reuse prior input sets.
            if let Some(ref input_set_id) = req.input_set_id {
                let input_set = self.get_input_set(input_set_id).await?;
                if input_set.flow_id != *flow_id {
                    return Err(QueueError::bad_request(
                        "input_set_flow_mismatch",
                        "The provided input_set_id does not belong to the requested flow_id.",
                    ));
                }
                if let Some(obj) = input_set.values.as_object() {
                    for (k, v) in obj {
                        merged_inputs.insert(k.clone(), v.clone());
                    }
                }
            }

            if let Some(ref payload) = req.input_payload {
                let obj = payload.as_object().ok_or_else(|| {
                    QueueError::bad_request(
                        "invalid_input_payload",
                        "input_payload must be a JSON object.",
                    )
                })?;
                for (k, v) in obj {
                    merged_inputs.insert(k.clone(), v.clone());
                }
            }

            let defs = self.load_flow_inputs(flow_id).await?;
            validate_merged_inputs(&defs, &flow_config, &mut merged_inputs)?;
        } else if let Some(ref payload) = req.input_payload {
            let obj = payload.as_object().ok_or_else(|| {
                QueueError::bad_request(
                    "invalid_input_payload",
                    "input_payload must be a JSON object.",
                )
            })?;
            for (k, v) in obj {
                merged_inputs.insert(k.clone(), v.clone());
            }
        }

        let target_device_ids = normalize_ids(req.target_device_ids);
        let target_group_ids = normalize_ids(req.target_group_ids);
        let has_explicit_target = req.device_id.is_some()
            || req.device_group_id.is_some()
            || !target_device_ids.is_empty()
            || !target_group_ids.is_empty();
        let allocation_mode = req.allocation_mode.unwrap_or(if has_explicit_target {
            AllocationMode::Manual
        } else {
            AllocationMode::Auto
        });

        let id = req
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(new_id);
        let now = now_utc();
        let now_s = fmt_ts(now);
        let priority = req.priority.unwrap_or(DEFAULT_RUN_PRIORITY);
        let trigger_source = req
            .trigger_source
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "api".to_owned());
        let input_payload = Value::Object(merged_inputs);
        let auto_continue = req.auto_continue_after_disconnect.unwrap_or(false);
        if let Some(app) = flow_app.as_deref() {
            let browser_flow = browser_origin(Some(app));
            if req
                .current_app
                .as_deref()
                .is_some_and(|app| browser_origin(Some(app)) != browser_flow)
                || req
                    .device_id
                    .as_deref()
                    .is_some_and(|id| is_browser(id) != browser_flow)
            {
                return Err(QueueError::bad_request(
                    "incompatible_device",
                    "Select a device compatible with the flow's platform.",
                ));
            }
        }
        let current_app = req.current_app.or(flow_app);
        let target_devices_val = json!(target_device_ids);
        let target_groups_val = json!(target_group_ids);
        let account_check_val = req
            .account_check
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| QueueError::bad_request("invalid_account_check", e.to_string()))?;

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO runs (
                        id, user_uuid_id, flow_id, input_set_id, device_id, device_group_id,
                        target_device_ids_json, target_group_ids_json, allocation_mode, status,
                        priority, trigger_source, input_payload_json,
                        auto_continue_after_disconnect, account_check_json, current_app,
                        planner_version, scorer_version, decision_wait_seconds,
                        scheduled_for, created_at, updated_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'queued', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&user_uuid_id)
                .bind(&req.flow_id)
                .bind(&req.input_set_id)
                .bind(&req.device_id)
                .bind(&req.device_group_id)
                .bind(target_devices_val.to_string())
                .bind(target_groups_val.to_string())
                .bind(allocation_mode.as_str())
                .bind(priority)
                .bind(&trigger_source)
                .bind(input_payload.to_string())
                .bind(i64::from(auto_continue))
                .bind(account_check_val.as_ref().map(|v| v.to_string()))
                .bind(&current_app)
                .bind(&req.planner_version)
                .bind(&req.scorer_version)
                .bind(req.decision_wait_seconds)
                .bind(scheduled_dt.map(fmt_ts))
                .bind(&now_s)
                .bind(&now_s)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO runs (
                        id, user_uuid_id, flow_id, input_set_id, device_id, device_group_id,
                        target_device_ids_json, target_group_ids_json, allocation_mode, status,
                        priority, trigger_source, input_payload_json,
                        auto_continue_after_disconnect, account_check_json, current_app,
                        planner_version, scorer_version, decision_wait_seconds,
                        scheduled_for, created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'queued', $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21)",
                )
                .bind(&id)
                .bind(&user_uuid_id)
                .bind(&req.flow_id)
                .bind(&req.input_set_id)
                .bind(&req.device_id)
                .bind(&req.device_group_id)
                .bind(&target_devices_val)
                .bind(&target_groups_val)
                .bind(allocation_mode.as_str())
                .bind(priority as i32)
                .bind(&trigger_source)
                .bind(&input_payload)
                .bind(auto_continue)
                .bind(&account_check_val)
                .bind(&current_app)
                .bind(&req.planner_version)
                .bind(&req.scorer_version)
                .bind(req.decision_wait_seconds.map(|v| v as i32))
                .bind(scheduled_dt)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.append_event(
            &id,
            None,
            "run_submitted",
            "info",
            "Run submitted to persistent queue.",
            json!({
                "priority": priority,
                "allocation_mode": allocation_mode.as_str(),
                "auto_continue_after_disconnect": auto_continue,
                "flow_id": req.flow_id,
                "input_set_id": req.input_set_id,
            }),
        )
        .await?;

        self.get_run(&id).await
    }

    async fn load_flow_meta(&self, flow_id: &str) -> Result<(String, Value), QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let row =
                    sqlx::query("SELECT package_name, config_json FROM saved_flows WHERE id = ?")
                        .bind(flow_id)
                        .fetch_optional(pool)
                        .await?
                        .ok_or_else(|| {
                            QueueError::not_found(
                                "flow_not_found",
                                format!("Flow '{flow_id}' not found."),
                            )
                        })?;
                let package_name: String = row.try_get("package_name")?;
                let config_raw: String = row.try_get("config_json")?;
                Ok((package_name, parse_json_or_default(&config_raw, json!({}))))
            }
            DbPool::Postgres(pool) => {
                let row =
                    sqlx::query("SELECT package_name, config_json FROM saved_flows WHERE id = $1")
                        .bind(flow_id)
                        .fetch_optional(pool)
                        .await?
                        .ok_or_else(|| {
                            QueueError::not_found(
                                "flow_not_found",
                                format!("Flow '{flow_id}' not found."),
                            )
                        })?;
                let package_name: String = row.try_get("package_name")?;
                let config: Value = row.try_get("config_json")?;
                Ok((package_name, config))
            }
        }
    }

    async fn load_flow_inputs(&self, flow_id: &str) -> Result<Vec<FlowInputDef>, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT input_key, input_type, is_required, is_secret, default_value_json, branch_name \
                     FROM flow_inputs WHERE flow_id = ?",
                )
                .bind(flow_id)
                .fetch_all(pool)
                .await?;
                let mut defs = Vec::with_capacity(rows.len());
                for row in rows {
                    let default_raw: Option<String> = row.try_get("default_value_json")?;
                    defs.push(FlowInputDef {
                        input_key: row.try_get("input_key")?,
                        input_type: row.try_get("input_type")?,
                        is_required: row.try_get::<i64, _>("is_required")? != 0,
                        is_secret: row.try_get::<i64, _>("is_secret")? != 0,
                        default_value: default_raw.and_then(|s| serde_json::from_str(&s).ok()),
                        branch_name: row.try_get("branch_name")?,
                    });
                }
                Ok(defs)
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    "SELECT input_key, input_type, is_required, is_secret, default_value_json, branch_name \
                     FROM flow_inputs WHERE flow_id = $1",
                )
                .bind(flow_id)
                .fetch_all(pool)
                .await?;
                let mut defs = Vec::with_capacity(rows.len());
                for row in rows {
                    defs.push(FlowInputDef {
                        input_key: row.try_get("input_key")?,
                        input_type: row.try_get("input_type")?,
                        is_required: row.try_get("is_required")?,
                        is_secret: row.try_get("is_secret")?,
                        default_value: row.try_get("default_value_json")?,
                        branch_name: row.try_get("branch_name")?,
                    });
                }
                Ok(defs)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Run queries
    // -------------------------------------------------------------------------

    pub async fn get_run(&self, run_id: &str) -> Result<Run, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let sql = format!("SELECT {} FROM runs WHERE id = ?", run_select_cols_sqlite());
                let row = sqlx::query(&sql)
                    .bind(run_id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found("run_not_found", format!("Run '{run_id}' not found."))
                    })?;
                run_from_sqlite_row(&row)
            }
            DbPool::Postgres(pool) => {
                let sql = format!(
                    "SELECT {} FROM runs WHERE id = $1",
                    run_select_cols_sqlite()
                );
                let row = sqlx::query(&sql)
                    .bind(run_id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found("run_not_found", format!("Run '{run_id}' not found."))
                    })?;
                run_from_pg_row(&row)
            }
        }
    }

    pub async fn get_run_detail(&self, run_id: &str) -> Result<RunDetail, QueueError> {
        let run = self.get_run(run_id).await?;
        let pause_notice = self.build_active_pause_notice(&run).await?;
        Ok(RunDetail { run, pause_notice })
    }

    async fn build_active_pause_notice(
        &self,
        run: &Run,
    ) -> Result<Option<PauseNotice>, QueueError> {
        match run.status {
            RunStatus::WaitingForDecision => {
                let decisions = self
                    .list_decisions(ListDecisionsQuery {
                        status: Some("pending".to_owned()),
                        run_id: Some(run.id.clone()),
                        limit: Some(1),
                    })
                    .await?;
                if let Some(d) = decisions.into_iter().next() {
                    if let Some(notice) = d.pause_notice {
                        return Ok(Some(notice));
                    }
                    return Ok(Some(PauseNotice {
                        run_id: run.id.clone(),
                        status: run.status,
                        reason: run
                            .pause_reason
                            .clone()
                            .unwrap_or_else(|| "decision_required".to_owned()),
                        decision_id: Some(d.id),
                        decision_type: Some(d.decision_type),
                        question: Some(d.question),
                        options: d.options,
                        reserved_device_id: run.reserved_device_id.clone(),
                        reservation_expires_at: run.reservation_expires_at.clone(),
                        observed_screen: run.last_observed_screen.clone(),
                    }));
                }
                Ok(None)
            }
            RunStatus::WaitingForSignIn
            | RunStatus::Paused
            | RunStatus::PausedUnknownOutcome
            | RunStatus::Disconnected => Ok(Some(PauseNotice {
                run_id: run.id.clone(),
                status: run.status,
                reason: run
                    .pause_reason
                    .clone()
                    .unwrap_or_else(|| run.status.as_str().to_owned()),
                decision_id: None,
                decision_type: None,
                question: None,
                options: Vec::new(),
                reserved_device_id: run.reserved_device_id.clone(),
                reservation_expires_at: run.reservation_expires_at.clone(),
                observed_screen: run.last_observed_screen.clone(),
            })),
            _ => Ok(None),
        }
    }

    pub async fn list_runs(&self, query: ListRunsQuery) -> Result<Vec<Run>, QueueError> {
        self.list_runs_scoped(query, None, false).await
    }

    pub async fn list_runs_for(
        &self,
        query: ListRunsQuery,
        user: Option<&str>,
    ) -> Result<Vec<Run>, QueueError> {
        self.list_runs_scoped(query, user, true).await
    }

    async fn list_runs_scoped(
        &self,
        query: ListRunsQuery,
        user: Option<&str>,
        include_external: bool,
    ) -> Result<Vec<Run>, QueueError> {
        let limit = query.limit.unwrap_or(100).clamp(1, 500);
        let offset = query.offset.unwrap_or(0).max(0);

        match &self.db {
            DbPool::Sqlite(pool) => {
                let mut qb: QueryBuilder<'_, Sqlite> = QueryBuilder::new(format!(
                    "SELECT {} FROM runs WHERE 1=1",
                    run_select_cols_sqlite()
                ));
                if !include_external {
                    qb.push(" AND NOT is_external");
                } else if let Some(owner) = user {
                    qb.push(" AND (NOT is_external OR user_uuid_id = ")
                        .push_bind(owner)
                        .push(")");
                } else {
                    qb.push(" AND (NOT is_external OR user_uuid_id IS NULL)");
                }
                if let Some(ref s) = query.status {
                    qb.push(" AND status = ").push_bind(s);
                }
                if let Some(ref d) = query.device_id {
                    qb.push(" AND (device_id = ")
                        .push_bind(d)
                        .push(" OR reserved_device_id = ")
                        .push_bind(d)
                        .push(")");
                }
                if let Some(ref f) = query.flow_id {
                    qb.push(" AND flow_id = ").push_bind(f);
                }
                qb.push(" ORDER BY priority DESC, created_at ASC, rowid ASC LIMIT ")
                    .push_bind(limit)
                    .push(" OFFSET ")
                    .push_bind(offset);

                let rows = qb.build().fetch_all(pool).await?;
                rows.iter().map(run_from_sqlite_row).collect()
            }
            DbPool::Postgres(pool) => {
                let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                    "SELECT {} FROM runs WHERE 1=1",
                    run_select_cols_sqlite()
                ));
                if !include_external {
                    qb.push(" AND NOT is_external");
                } else if let Some(owner) = user {
                    qb.push(" AND (NOT is_external OR user_uuid_id = ")
                        .push_bind(owner)
                        .push(")");
                } else {
                    qb.push(" AND (NOT is_external OR user_uuid_id IS NULL)");
                }
                if let Some(ref s) = query.status {
                    qb.push(" AND status = ").push_bind(s);
                }
                if let Some(ref d) = query.device_id {
                    qb.push(" AND (device_id = ")
                        .push_bind(d)
                        .push(" OR reserved_device_id = ")
                        .push_bind(d)
                        .push(")");
                }
                if let Some(ref f) = query.flow_id {
                    qb.push(" AND flow_id = ").push_bind(f);
                }
                qb.push(" ORDER BY priority DESC, created_at ASC, id ASC LIMIT ")
                    .push_bind(limit)
                    .push(" OFFSET ")
                    .push_bind(offset);

                let rows = qb.build().fetch_all(pool).await?;
                rows.iter().map(run_from_pg_row).collect()
            }
        }
    }

    pub async fn get_run_steps(&self, run_id: &str) -> Result<Vec<RunStep>, QueueError> {
        let _ = self.get_run(run_id).await?;
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT * FROM run_steps WHERE run_id = ? ORDER BY step_order ASC, attempt ASC, created_at ASC",
                )
                .bind(run_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(step_from_sqlite_row).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    "SELECT * FROM run_steps WHERE run_id = $1 ORDER BY step_order ASC, attempt ASC, created_at ASC",
                )
                .bind(run_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(step_from_pg_row).collect()
            }
        }
    }

    pub async fn get_run_events(&self, run_id: &str) -> Result<Vec<RunEvent>, QueueError> {
        let _ = self.get_run(run_id).await?;
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT * FROM run_events WHERE run_id = ? ORDER BY created_at ASC, rowid ASC",
                )
                .bind(run_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(event_from_sqlite_row).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    "SELECT * FROM run_events WHERE run_id = $1 ORDER BY created_at ASC, id ASC",
                )
                .bind(run_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(event_from_pg_row).collect()
            }
        }
    }

    pub async fn get_run_progress(&self, run_id: &str) -> Result<RunProgress, QueueError> {
        let run = self.get_run(run_id).await?;
        let steps = self.get_run_steps(run_id).await?;
        let events = self.get_run_events(run_id).await?;
        let pending_decisions = self
            .list_decisions(ListDecisionsQuery {
                status: Some("pending".to_owned()),
                run_id: Some(run_id.to_owned()),
                limit: Some(100),
            })
            .await?;

        let planned_steps: i64 = if let Some(ref flow_id) = run.flow_id {
            match &self.db {
                DbPool::Sqlite(pool) => {
                    sqlx::query_scalar("SELECT COUNT(*) FROM flow_steps WHERE flow_id = ?")
                        .bind(flow_id)
                        .fetch_one(pool)
                        .await?
                }
                DbPool::Postgres(pool) => {
                    sqlx::query_scalar("SELECT COUNT(*) FROM flow_steps WHERE flow_id = $1")
                        .bind(flow_id)
                        .fetch_one(pool)
                        .await?
                }
            }
        } else {
            0
        };

        let recorded_steps = steps.len() as i64;
        let total_steps = planned_steps.max(recorded_steps);
        let completed_steps = steps
            .iter()
            .filter(|s| s.outcome_kind.as_deref() == Some("success") || s.status == "completed")
            .count() as i64;
        let failed_steps = steps
            .iter()
            .filter(|s| s.outcome_kind.as_deref() == Some("failed") || s.status == "failed")
            .count() as i64;
        let unknown_outcome_steps = steps
            .iter()
            .filter(|s| s.outcome_kind.as_deref() == Some("unknown"))
            .count() as i64;

        let progress_percent = if run.status == RunStatus::Completed {
            100
        } else if total_steps > 0 {
            ((completed_steps * 100) / total_steps).clamp(0, 100)
        } else {
            0
        };

        let active_pause_notice = self.build_active_pause_notice(&run).await?;

        Ok(RunProgress {
            run_id: run.id,
            status: run.status,
            device_id: run.device_id,
            reserved_device_id: run.reserved_device_id,
            reservation_expires_at: run.reservation_expires_at,
            pause_reason: run.pause_reason,
            pause_requested: run.pause_requested,
            current_app: run.current_app,
            current_child_flow_id: run.current_child_flow_id,
            current_step_order: run.current_step_order,
            total_steps,
            completed_steps,
            failed_steps,
            unknown_outcome_steps,
            progress_percent,
            pending_decision_count: pending_decisions.len() as i64,
            last_observed_screen: run.last_observed_screen,
            last_event: events.into_iter().last(),
            active_pause_notice,
            updated_at: run.updated_at,
        })
    }

    pub async fn delete_run(&self, run_id: &str, force: bool) -> Result<(), QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status == RunStatus::Running && !force {
            return Err(QueueError::conflict(
                "run_active",
                "Cannot delete an actively running run without force=true.",
                None,
            ));
        }
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query("DELETE FROM runs WHERE id = ?")
                    .bind(run_id)
                    .execute(pool)
                    .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query("DELETE FROM runs WHERE id = $1")
                    .bind(run_id)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Atomic claim & worker heartbeat
    // -------------------------------------------------------------------------

    pub async fn claim_next_run(
        &self,
        device_id: &str,
        worker_id: &str,
        group_ids: &[String],
    ) -> Result<Option<Run>, QueueError> {
        self.claim_next_run_with_policy(device_id, worker_id, group_ids, true)
            .await
    }

    pub async fn claim_next_run_with_policy(
        &self,
        device_id: &str,
        worker_id: &str,
        group_ids: &[String],
        allow_unpinned: bool,
    ) -> Result<Option<Run>, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                self.claim_next_run_sqlite(pool, device_id, worker_id, group_ids, allow_unpinned)
                    .await
            }
            DbPool::Postgres(pool) => {
                self.claim_next_run_pg(pool, device_id, worker_id, group_ids, allow_unpinned)
                    .await
            }
        }
    }

    async fn claim_next_run_sqlite(
        &self,
        pool: &SqlitePool,
        device_id: &str,
        worker_id: &str,
        group_ids: &[String],
        allow_unpinned: bool,
    ) -> Result<Option<Run>, QueueError> {
        for attempt in 0..12u32 {
            let mut conn = pool.acquire().await?;
            if let Err(err) = sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await {
                let msg = err.to_string().to_ascii_lowercase();
                if (msg.contains("locked") || msg.contains("busy")) && attempt < 11 {
                    drop(conn);
                    tokio::time::sleep(Duration::from_millis(10 + u64::from(attempt) * 5)).await;
                    continue;
                }
                return Err(QueueError::from(err));
            }

            let res: Result<Option<String>, QueueError> = async {
                let is_stopped: i64 =
                    sqlx::query_scalar("SELECT is_stopped FROM queue_control WHERE id = 1")
                        .fetch_one(&mut *conn)
                        .await?;
                if is_stopped != 0 {
                    return Ok(None);
                }

                // A device cannot run if it already has an active or reserved run.
                let busy_count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM runs WHERE \
                     (NOT is_external AND status = 'running' AND (device_id = ? OR reserved_device_id = ?)) \
                     OR (status IN ('waiting_for_sign_in', 'waiting_for_decision', 'paused_unknown_outcome') \
                         AND reserved_device_id = ?)",
                )
                .bind(device_id)
                .bind(device_id)
                .bind(device_id)
                .fetch_one(&mut *conn)
                .await?;
                if busy_count > 0 {
                    return Ok(None);
                }

                let sql = format!(
                    "SELECT {} FROM runs WHERE NOT is_external AND status = 'queued' AND claimed_by_worker IS NULL \
                     ORDER BY priority DESC, created_at ASC, rowid ASC",
                    run_select_cols_sqlite()
                );
                let rows = sqlx::query(&sql).fetch_all(&mut *conn).await?;
                let now = now_utc();
                let mut candidate_id = None;
                for row in &rows {
                    let run = run_from_sqlite_row(row)?;
                    let pinned_to_device = run.device_id.as_deref() == Some(device_id);
                    if (allow_unpinned || pinned_to_device)
                        && is_run_eligible_for_device(&run, device_id, group_ids, now)
                    {
                        candidate_id = Some(run.id);
                        break;
                    }
                }

                let Some(run_id) = candidate_id else {
                    return Ok(None);
                };

                let now_s = fmt_ts(now);
                let updated = sqlx::query(
                    "UPDATE runs SET status = 'running', device_id = ?, reserved_device_id = ?, \
                     claimed_by_worker = ?, claimed_at = ?, heartbeat_at = ?, \
                     started_at = COALESCE(started_at, ?), updated_at = ? \
                     WHERE id = ? AND status = 'queued' AND claimed_by_worker IS NULL",
                )
                .bind(device_id)
                .bind(device_id)
                .bind(worker_id)
                .bind(&now_s)
                .bind(&now_s)
                .bind(&now_s)
                .bind(&now_s)
                .bind(&run_id)
                .execute(&mut *conn)
                .await?;

                if updated.rows_affected() != 1 {
                    return Ok(None);
                }

                sqlx::query(
                    "INSERT INTO run_events (id, run_id, run_step_id, event_type, severity, message, payload_json, created_at) \
                     VALUES (?, ?, NULL, 'run_claimed', 'info', 'Run claimed by worker.', ?, ?)",
                )
                .bind(new_id())
                .bind(&run_id)
                .bind(json!({ "device_id": device_id, "worker_id": worker_id }).to_string())
                .bind(&now_s)
                .execute(&mut *conn)
                .await?;

                Ok(Some(run_id))
            }
            .await;

            match res {
                Ok(claimed_id) => {
                    sqlx::query("COMMIT").execute(&mut *conn).await?;
                    drop(conn);
                    return match claimed_id {
                        Some(id) => Ok(Some(self.get_run(&id).await?)),
                        None => Ok(None),
                    };
                }
                Err(err) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    return Err(err);
                }
            }
        }

        Err(QueueError::Database(
            "failed to acquire SQLite write lock for atomic claim".to_owned(),
        ))
    }

    async fn claim_next_run_pg(
        &self,
        pool: &PgPool,
        device_id: &str,
        worker_id: &str,
        group_ids: &[String],
        allow_unpinned: bool,
    ) -> Result<Option<Run>, QueueError> {
        let mut tx = pool.begin().await?;

        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(device_id)
            .execute(&mut *tx)
            .await?;

        let is_stopped: bool =
            sqlx::query_scalar("SELECT is_stopped FROM queue_control WHERE id = 1")
                .fetch_one(&mut *tx)
                .await?;
        if is_stopped {
            tx.commit().await?;
            return Ok(None);
        }

        let busy_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runs WHERE \
             (NOT is_external AND status = 'running' AND (device_id = $1 OR reserved_device_id = $1)) \
             OR (status IN ('waiting_for_sign_in', 'waiting_for_decision', 'paused_unknown_outcome') \
                 AND reserved_device_id = $1)",
        )
        .bind(device_id)
        .fetch_one(&mut *tx)
        .await?;
        if busy_count > 0 {
            tx.commit().await?;
            return Ok(None);
        }

        let sql = format!(
            "SELECT {} FROM runs WHERE NOT is_external AND status = 'queued' AND claimed_by_worker IS NULL \
             ORDER BY priority DESC, created_at ASC, id ASC FOR UPDATE SKIP LOCKED",
            run_select_cols_sqlite()
        );
        let rows = sqlx::query(&sql).fetch_all(&mut *tx).await?;
        let now = now_utc();
        let mut candidate_id = None;
        for row in &rows {
            let run = run_from_pg_row(row)?;
            let pinned_to_device = run.device_id.as_deref() == Some(device_id);
            if (allow_unpinned || pinned_to_device)
                && is_run_eligible_for_device(&run, device_id, group_ids, now)
            {
                candidate_id = Some(run.id);
                break;
            }
        }

        let Some(run_id) = candidate_id else {
            tx.commit().await?;
            return Ok(None);
        };

        let updated = sqlx::query(
            "UPDATE runs SET status = 'running', device_id = $1, reserved_device_id = $1, \
             claimed_by_worker = $2, claimed_at = $3, heartbeat_at = $3, \
             started_at = COALESCE(started_at, $3), updated_at = $3 \
             WHERE id = $4 AND status = 'queued' AND claimed_by_worker IS NULL",
        )
        .bind(device_id)
        .bind(worker_id)
        .bind(now)
        .bind(&run_id)
        .execute(&mut *tx)
        .await?;

        if updated.rows_affected() != 1 {
            tx.commit().await?;
            return Ok(None);
        }

        sqlx::query(
            "INSERT INTO run_events (id, run_id, run_step_id, event_type, severity, message, payload_json, created_at) \
             VALUES ($1, $2, NULL, 'run_claimed', 'info', 'Run claimed by worker.', $3, $4)",
        )
        .bind(new_id())
        .bind(&run_id)
        .bind(json!({ "device_id": device_id, "worker_id": worker_id }))
        .bind(now)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(Some(self.get_run(&run_id).await?))
    }

    pub async fn heartbeat(&self, run_id: &str, worker_id: &str) -> Result<(), QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET heartbeat_at = ?, updated_at = ? WHERE id = ? AND claimed_by_worker = ? AND status = 'running'",
                )
                .bind(&now_s)
                .bind(&now_s)
                .bind(run_id)
                .bind(worker_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET heartbeat_at = $1, updated_at = $1 WHERE id = $2 AND claimed_by_worker = $3 AND status = 'running'",
                )
                .bind(now)
                .bind(run_id)
                .bind(worker_id)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn update_run_execution_context(
        &self,
        run_id: &str,
        current_app: Option<&str>,
        current_child_flow_id: Option<&str>,
    ) -> Result<(), QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET current_app = COALESCE(?, current_app), \
                     current_child_flow_id = ?, updated_at = ? WHERE id = ?",
                )
                .bind(current_app)
                .bind(current_child_flow_id)
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET current_app = COALESCE($1, current_app), \
                     current_child_flow_id = $2, updated_at = $3 WHERE id = $4",
                )
                .bind(current_app)
                .bind(current_child_flow_id)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }
    // -------------------------------------------------------------------------

    pub async fn record_step_intent(
        &self,
        run_id: &str,
        req: RecordStepIntentRequest,
    ) -> Result<RunStep, QueueError> {
        let run = self.get_run(run_id).await?;
        let step_id = new_id();
        let now = now_utc();
        let now_s = fmt_ts(now);
        let attempt = req.attempt.max(1);
        let device_id = req.device_id.or(run.device_id);
        let safe_intent = redact_feedback_value(&req.intent, &self.redactor, &mut Vec::new(), "");

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO run_steps (
                        id, run_id, flow_step_id, step_order, step_name, status, attempt,
                        intent_json, repeatable, device_id, started_at, created_at, updated_at
                    ) VALUES (?, ?, ?, ?, ?, 'running', ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&step_id)
                .bind(run_id)
                .bind(&req.flow_step_id)
                .bind(req.step_order)
                .bind(&req.step_name)
                .bind(attempt)
                .bind(safe_intent.to_string())
                .bind(i64::from(req.repeatable))
                .bind(&device_id)
                .bind(&now_s)
                .bind(&now_s)
                .bind(&now_s)
                .execute(pool)
                .await?;

                sqlx::query(
                    "UPDATE runs SET current_step_order = ?, heartbeat_at = ?, updated_at = ? WHERE id = ?",
                )
                .bind(req.step_order)
                .bind(&now_s)
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO run_steps (
                        id, run_id, flow_step_id, step_order, step_name, status, attempt,
                        intent_json, repeatable, device_id, started_at, created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, $5, 'running', $6, $7, $8, $9, $10, $10, $10)",
                )
                .bind(&step_id)
                .bind(run_id)
                .bind(&req.flow_step_id)
                .bind(req.step_order as i32)
                .bind(&req.step_name)
                .bind(attempt as i32)
                .bind(&safe_intent)
                .bind(req.repeatable)
                .bind(&device_id)
                .bind(now)
                .execute(pool)
                .await?;

                sqlx::query(
                    "UPDATE runs SET current_step_order = $1, heartbeat_at = $2, updated_at = $2 WHERE id = $3",
                )
                .bind(req.step_order as i32)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }

        self.append_event(
            run_id,
            Some(&step_id),
            "step_intent_recorded",
            "info",
            &format!("Recorded intent for step '{}'.", req.step_name),
            json!({
                "step_order": req.step_order,
                "attempt": attempt,
                "repeatable": req.repeatable,
                "intent": safe_intent,
            }),
        )
        .await?;

        self.get_run_step(&step_id).await
    }

    pub async fn record_step_outcome(
        &self,
        run_id: &str,
        req: RecordStepOutcomeRequest,
    ) -> Result<RunStep, QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                let updated = sqlx::query(
                    "UPDATE run_steps SET status = ?, outcome_kind = ?, screen_id = COALESCE(?, screen_id), \
                     output_json = ?, observed_screen_json = ?, duration_ms = ?, \
                     error_code = ?, error_message = ?, finished_at = ?, updated_at = ? \
                     WHERE id = ? AND run_id = ?",
                )
                .bind(&req.status)
                .bind(req.outcome_kind.as_str())
                .bind(&req.screen_id)
                .bind(req.output.as_ref().map(|v| v.to_string()))
                .bind(req.observed_screen.as_ref().map(|v| v.to_string()))
                .bind(req.duration_ms)
                .bind(&req.error_code)
                .bind(&req.error_message)
                .bind(&now_s)
                .bind(&now_s)
                .bind(&req.step_id)
                .bind(run_id)
                .execute(pool)
                .await?;
                if updated.rows_affected() == 0 {
                    return Err(QueueError::not_found(
                        "run_step_not_found",
                        format!("Run step '{}' not found on run '{run_id}'.", req.step_id),
                    ));
                }

                if let Some(ref screen) = req.observed_screen {
                    sqlx::query(
                        "UPDATE runs SET last_observed_screen_json = ?, heartbeat_at = ?, updated_at = ? WHERE id = ?",
                    )
                    .bind(screen.to_string())
                    .bind(&now_s)
                    .bind(&now_s)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
            }
            DbPool::Postgres(pool) => {
                let updated = sqlx::query(
                    "UPDATE run_steps SET status = $1, outcome_kind = $2, screen_id = COALESCE($3, screen_id), \
                     output_json = $4, observed_screen_json = $5, duration_ms = $6, \
                     error_code = $7, error_message = $8, finished_at = $9, updated_at = $9 \
                     WHERE id = $10 AND run_id = $11",
                )
                .bind(&req.status)
                .bind(req.outcome_kind.as_str())
                .bind(&req.screen_id)
                .bind(&req.output)
                .bind(&req.observed_screen)
                .bind(req.duration_ms)
                .bind(&req.error_code)
                .bind(&req.error_message)
                .bind(now)
                .bind(&req.step_id)
                .bind(run_id)
                .execute(pool)
                .await?;
                if updated.rows_affected() == 0 {
                    return Err(QueueError::not_found(
                        "run_step_not_found",
                        format!("Run step '{}' not found on run '{run_id}'.", req.step_id),
                    ));
                }

                if let Some(ref screen) = req.observed_screen {
                    sqlx::query(
                        "UPDATE runs SET last_observed_screen_json = $1, heartbeat_at = $2, updated_at = $2 WHERE id = $3",
                    )
                    .bind(screen)
                    .bind(now)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
            }
        }

        self.append_event(
            run_id,
            Some(&req.step_id),
            "step_outcome_recorded",
            if matches!(
                req.outcome_kind,
                StepOutcomeKind::Failed | StepOutcomeKind::Unknown
            ) {
                "warning"
            } else {
                "info"
            },
            &format!("Step outcome recorded as '{}'.", req.outcome_kind.as_str()),
            json!({
                "outcome_kind": req.outcome_kind.as_str(),
                "status": req.status,
                "duration_ms": req.duration_ms,
                "error_code": req.error_code,
            }),
        )
        .await?;

        // A5.2: NEVER auto-retry an unknown external-effect outcome; pause immediately.
        if req.outcome_kind == StepOutcomeKind::Unknown {
            self.pause_for_unknown_outcome(
                run_id,
                req.error_message
                    .as_deref()
                    .unwrap_or("External-effect outcome is unknown; manual review required."),
                req.observed_screen.as_ref(),
            )
            .await?;
        }

        self.get_run_step(&req.step_id).await
    }

    async fn get_run_step(&self, step_id: &str) -> Result<RunStep, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query("SELECT * FROM run_steps WHERE id = ?")
                    .bind(step_id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found(
                            "run_step_not_found",
                            format!("Run step '{step_id}' not found."),
                        )
                    })?;
                step_from_sqlite_row(&row)
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query("SELECT * FROM run_steps WHERE id = $1")
                    .bind(step_id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found(
                            "run_step_not_found",
                            format!("Run step '{step_id}' not found."),
                        )
                    })?;
                step_from_pg_row(&row)
            }
        }
    }

    async fn has_unknown_outcome_step(&self, run_id: &str) -> Result<bool, QueueError> {
        let count: i64 =
            match &self.db {
                DbPool::Sqlite(pool) => sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run_steps WHERE run_id = ? AND outcome_kind = 'unknown'",
                )
                .bind(run_id)
                .fetch_one(pool)
                .await?,
                DbPool::Postgres(pool) => sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run_steps WHERE run_id = $1 AND outcome_kind = 'unknown'",
                )
                .bind(run_id)
                .fetch_one(pool)
                .await?,
            };
        Ok(count > 0)
    }

    // -------------------------------------------------------------------------
    // Completion, failure, boundary pause, disconnect, unknown outcome
    // -------------------------------------------------------------------------

    pub async fn complete_run(
        &self,
        run_id: &str,
        result: Option<Value>,
    ) -> Result<Run, QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status.is_terminal() {
            return Ok(run);
        }
        let now = now_utc();
        let now_s = fmt_ts(now);
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'completed', result_json = ?, pause_reason = NULL, \
                     pause_requested = 0, reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, finished_at = ?, updated_at = ? \
                     WHERE id = ? AND status NOT IN ('completed', 'failed', 'cancelled', 'stopped')",
                )
                .bind(result.as_ref().map(|v| v.to_string()))
                .bind(&now_s)
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'completed', result_json = $1, pause_reason = NULL, \
                     pause_requested = FALSE, reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, finished_at = $2, updated_at = $2 \
                     WHERE id = $3 AND status NOT IN ('completed', 'failed', 'cancelled', 'stopped')",
                )
                .bind(&result)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }
        self.append_event(
            run_id,
            None,
            "run_completed",
            "info",
            "Run completed successfully.",
            json!({}),
        )
        .await?;
        self.get_run(run_id).await
    }

    pub async fn fail_run(
        &self,
        run_id: &str,
        error_code: &str,
        error_message: &str,
        observed_screen: Option<&Value>,
    ) -> Result<Run, QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status.is_terminal() {
            return Ok(run);
        }
        let now = now_utc();
        let now_s = fmt_ts(now);
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'failed', error_code = ?, error_message = ?, \
                     last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                     pause_requested = 0, reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, finished_at = ?, updated_at = ? \
                     WHERE id = ? AND status NOT IN ('completed', 'failed', 'cancelled', 'stopped')",
                )
                .bind(error_code)
                .bind(error_message)
                .bind(observed_screen.map(|v| v.to_string()))
                .bind(&now_s)
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'failed', error_code = $1, error_message = $2, \
                     last_observed_screen_json = COALESCE($3, last_observed_screen_json), \
                     pause_requested = FALSE, reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, finished_at = $4, updated_at = $4 \
                     WHERE id = $5 AND status NOT IN ('completed', 'failed', 'cancelled', 'stopped')",
                )
                .bind(error_code)
                .bind(error_message)
                .bind(observed_screen)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }
        self.append_event(
            run_id,
            None,
            "run_failed",
            "error",
            error_message,
            json!({ "error_code": error_code }),
        )
        .await?;
        self.get_run(run_id).await
    }

    pub async fn pause_for_unknown_outcome(
        &self,
        run_id: &str,
        reason: &str,
        observed_screen: Option<&Value>,
    ) -> Result<Run, QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'paused_unknown_outcome', pause_reason = ?, \
                     pause_requested = 0, reserved_device_id = COALESCE(reserved_device_id, device_id), \
                     reservation_expires_at = NULL, claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                     updated_at = ? WHERE id = ?",
                )
                .bind(reason)
                .bind(observed_screen.map(|v| v.to_string()))
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'paused_unknown_outcome', pause_reason = $1, \
                     pause_requested = FALSE, reserved_device_id = COALESCE(reserved_device_id, device_id), \
                     reservation_expires_at = NULL, claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE($2, last_observed_screen_json), \
                     updated_at = $3 WHERE id = $4",
                )
                .bind(reason)
                .bind(observed_screen)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }
        self.append_event(
            run_id,
            None,
            "unknown_outcome_paused",
            "warning",
            "Run paused because an external-effect outcome is unknown. Automatic retry is disabled.",
            json!({ "reason": reason }),
        )
        .await?;
        self.get_run(run_id).await
    }

    pub async fn request_pause(
        &self,
        run_id: &str,
        req: PauseRunRequest,
    ) -> Result<Run, QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status.is_terminal() {
            return Err(QueueError::conflict(
                "run_terminal",
                "Cannot pause a completed, failed, cancelled, or stopped run.",
                None,
            ));
        }

        let reason = req.reason.unwrap_or_else(|| "manual_pause".to_owned());
        let now = now_utc();
        let now_s = fmt_ts(now);

        if run.status == RunStatus::Running {
            // Explicit API pause waits for current action boundary before releasing device.
            match &self.db {
                DbPool::Sqlite(pool) => {
                    sqlx::query(
                        "UPDATE runs SET pause_requested = 1, pause_reason = ?, \
                         last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                         updated_at = ? WHERE id = ?",
                    )
                    .bind(&reason)
                    .bind(req.observed_screen.as_ref().map(|v| v.to_string()))
                    .bind(&now_s)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
                DbPool::Postgres(pool) => {
                    sqlx::query(
                        "UPDATE runs SET pause_requested = TRUE, pause_reason = $1, \
                         last_observed_screen_json = COALESCE($2, last_observed_screen_json), \
                         updated_at = $3 WHERE id = $4",
                    )
                    .bind(&reason)
                    .bind(&req.observed_screen)
                    .bind(now)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
            }
            self.append_event(
                run_id,
                None,
                "pause_requested",
                "info",
                "Pause requested; run will pause at the next action boundary and release the device.",
                json!({ "reason": reason }),
            )
            .await?;
        } else {
            // Non-running run pauses immediately and releases any device reservation.
            match &self.db {
                DbPool::Sqlite(pool) => {
                    sqlx::query(
                        "UPDATE runs SET status = 'paused', pause_requested = 0, pause_reason = ?, \
                         reserved_device_id = NULL, reservation_expires_at = NULL, \
                         claimed_by_worker = NULL, claimed_at = NULL, \
                         last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                         updated_at = ? WHERE id = ?",
                    )
                    .bind(&reason)
                    .bind(req.observed_screen.as_ref().map(|v| v.to_string()))
                    .bind(&now_s)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
                DbPool::Postgres(pool) => {
                    sqlx::query(
                        "UPDATE runs SET status = 'paused', pause_requested = FALSE, pause_reason = $1, \
                         reserved_device_id = NULL, reservation_expires_at = NULL, \
                         claimed_by_worker = NULL, claimed_at = NULL, \
                         last_observed_screen_json = COALESCE($2, last_observed_screen_json), \
                         updated_at = $3 WHERE id = $4",
                    )
                    .bind(&reason)
                    .bind(&req.observed_screen)
                    .bind(now)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
            }
            self.append_event(
                run_id,
                None,
                "run_paused",
                "info",
                "Run paused and device released.",
                json!({ "reason": reason }),
            )
            .await?;
        }

        self.get_run(run_id).await
    }

    pub async fn finalize_boundary_pause(
        &self,
        run_id: &str,
        observed_screen: Option<&Value>,
    ) -> Result<Run, QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'paused', pause_requested = 0, \
                     pause_reason = COALESCE(pause_reason, 'boundary_pause'), \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                     updated_at = ? WHERE id = ? AND status = 'running'",
                )
                .bind(observed_screen.map(|v| v.to_string()))
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'paused', pause_requested = FALSE, \
                     pause_reason = COALESCE(pause_reason, 'boundary_pause'), \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE($1, last_observed_screen_json), \
                     updated_at = $2 WHERE id = $3 AND status = 'running'",
                )
                .bind(observed_screen)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }
        self.append_event(
            run_id,
            None,
            "run_paused",
            "info",
            "Run paused at action boundary and device released.",
            json!({ "observed_screen": observed_screen }),
        )
        .await?;
        self.get_run(run_id).await
    }

    pub async fn handle_disconnect(
        &self,
        run_id: &str,
        reason: &str,
        observed_screen: Option<&Value>,
    ) -> Result<Run, QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status.is_terminal() {
            return Ok(run);
        }

        // A5.2: Even if auto_continue_after_disconnect is ON, NEVER auto-retry unknown outcomes.
        if self.has_unknown_outcome_step(run_id).await? {
            return self
                .pause_for_unknown_outcome(run_id, reason, observed_screen)
                .await;
        }

        let control = self.get_queue_control().await?;
        let should_auto_continue = run.auto_continue_after_disconnect && !control.is_stopped;
        let next_status = if should_auto_continue {
            "queued"
        } else {
            "disconnected"
        };
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = ?, pause_reason = ?, pause_requested = 0, \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                     updated_at = ? WHERE id = ?",
                )
                .bind(next_status)
                .bind(reason)
                .bind(observed_screen.map(|v| v.to_string()))
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = $1, pause_reason = $2, pause_requested = FALSE, \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE($3, last_observed_screen_json), \
                     updated_at = $4 WHERE id = $5",
                )
                .bind(next_status)
                .bind(reason)
                .bind(observed_screen)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }

        self.append_event(
            run_id,
            None,
            if should_auto_continue {
                "run_disconnect_requeued"
            } else {
                "run_disconnected"
            },
            "warning",
            if should_auto_continue {
                "Device disconnected; run preserved and re-queued because auto_continue_after_disconnect is enabled."
            } else {
                "Device disconnected; run preserved and paused awaiting explicit API resume."
            },
            json!({
                "reason": reason,
                "auto_continue_after_disconnect": run.auto_continue_after_disconnect,
                "queue_stopped": control.is_stopped,
                "current_step_order": run.current_step_order,
            }),
        )
        .await?;

        self.get_run(run_id).await
    }

    // -------------------------------------------------------------------------
    // A3: Human sign-in takeover
    // -------------------------------------------------------------------------

    pub async fn pause_for_sign_in(
        &self,
        run_id: &str,
        reason: &str,
        observed_screen: Option<&Value>,
    ) -> Result<(Run, PauseNotice), QueueError> {
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'waiting_for_sign_in', pause_reason = ?, \
                     pause_requested = 0, reserved_device_id = COALESCE(device_id, reserved_device_id), \
                     reservation_expires_at = NULL, claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                     updated_at = ? WHERE id = ?",
                )
                .bind(reason)
                .bind(observed_screen.map(|v| v.to_string()))
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'waiting_for_sign_in', pause_reason = $1, \
                     pause_requested = FALSE, reserved_device_id = COALESCE(device_id, reserved_device_id), \
                     reservation_expires_at = NULL, claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE($2, last_observed_screen_json), \
                     updated_at = $3 WHERE id = $4",
                )
                .bind(reason)
                .bind(observed_screen)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }

        let run = self.get_run(run_id).await?;
        let notice = PauseNotice {
            run_id: run.id.clone(),
            status: run.status,
            reason: reason.to_owned(),
            decision_id: None,
            decision_type: None,
            question: None,
            options: Vec::new(),
            reserved_device_id: run.reserved_device_id.clone(),
            reservation_expires_at: None,
            observed_screen: run.last_observed_screen.clone(),
        };

        self.append_event(
            run_id,
            None,
            "sign_in_takeover_requested",
            "warning",
            "Run paused for human sign-in takeover; affected device is reserved.",
            json!({ "reason": reason, "reserved_device_id": run.reserved_device_id }),
        )
        .await?;

        Ok((run, notice))
    }

    // -------------------------------------------------------------------------
    // A8/A9: Durable unforeseen decisions & reservation timeout release
    // -------------------------------------------------------------------------

    pub async fn pause_for_decision(
        &self,
        run_id: &str,
        req: CreateDecisionRequest,
        user_uuid_id: Option<String>,
    ) -> Result<(Run, PendingDecision, PauseNotice), QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status.is_terminal() {
            return Err(QueueError::conflict(
                "run_terminal",
                "Cannot create a pending decision for a terminal run.",
                None,
            ));
        }

        let question = req.question.trim().to_owned();
        if question.is_empty() {
            return Err(QueueError::bad_request(
                "invalid_decision_question",
                "Decision question must not be empty.",
            ));
        }

        let control = self.get_queue_control().await?;
        let wait_seconds = match req.wait_seconds.or(run.decision_wait_seconds) {
            Some(w) => validate_wait_seconds(w)?,
            None => control.default_decision_wait_seconds.max(1),
        };

        let now = now_utc();
        let now_s = fmt_ts(now);
        let expires_dt = now + ChronoDuration::seconds(wait_seconds);
        let expires_s = fmt_ts(expires_dt);
        let decision_id = new_id();
        let reason = req.reason.unwrap_or_else(|| "decision_required".to_owned());
        let reserved_device_id = run
            .device_id
            .clone()
            .or_else(|| run.reserved_device_id.clone());
        let observed = req
            .observed_screen
            .clone()
            .or_else(|| run.last_observed_screen.clone());

        let notice = PauseNotice {
            run_id: run.id.clone(),
            status: RunStatus::WaitingForDecision,
            reason: reason.clone(),
            decision_id: Some(decision_id.clone()),
            decision_type: Some(req.decision_type.clone()),
            question: Some(question.clone()),
            options: req.options.clone(),
            reserved_device_id: reserved_device_id.clone(),
            reservation_expires_at: Some(expires_s.clone()),
            observed_screen: observed.clone(),
        };

        let options_val = serde_json::to_value(&req.options)
            .map_err(|e| QueueError::bad_request("invalid_decision_options", e.to_string()))?;
        let notice_val =
            serde_json::to_value(&notice).map_err(|e| QueueError::Database(e.to_string()))?;

        // Build target context from explicit context or current run/screen state for A9.3.
        let target_context = req.target_context.unwrap_or_else(|| {
            json!({
                "app": extract_package_name(observed.as_ref()).or_else(|| run.current_app.clone()),
                "screen_id": extract_screen_id(observed.as_ref()),
                "step_order": run.current_step_order,
            })
        });

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO pending_decisions (
                        id, user_uuid_id, run_id, run_step_id, decision_type, prompt,
                        options_json, status, target_context_json, wait_seconds,
                        pause_notice_json, expires_at, created_at, updated_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?)",
                )
                .bind(&decision_id)
                .bind(user_uuid_id.or(run.user_uuid_id.clone()))
                .bind(run_id)
                .bind(&req.run_step_id)
                .bind(&req.decision_type)
                .bind(&question)
                .bind(options_val.to_string())
                .bind(target_context.to_string())
                .bind(wait_seconds)
                .bind(notice_val.to_string())
                .bind(&expires_s)
                .bind(&now_s)
                .bind(&now_s)
                .execute(pool)
                .await?;

                sqlx::query(
                    "UPDATE runs SET status = 'waiting_for_decision', pause_reason = ?, \
                     pause_requested = 0, reserved_device_id = ?, reservation_expires_at = ?, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                     updated_at = ? WHERE id = ?",
                )
                .bind(&reason)
                .bind(&reserved_device_id)
                .bind(&expires_s)
                .bind(observed.as_ref().map(|v| v.to_string()))
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO pending_decisions (
                        id, user_uuid_id, run_id, run_step_id, decision_type, prompt,
                        options_json, status, target_context_json, wait_seconds,
                        pause_notice_json, expires_at, created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, $9, $10, $11, $12, $12)",
                )
                .bind(&decision_id)
                .bind(user_uuid_id.or(run.user_uuid_id.clone()))
                .bind(run_id)
                .bind(&req.run_step_id)
                .bind(&req.decision_type)
                .bind(&question)
                .bind(&options_val)
                .bind(&target_context)
                .bind(wait_seconds as i32)
                .bind(&notice_val)
                .bind(expires_dt)
                .bind(now)
                .execute(pool)
                .await?;

                sqlx::query(
                    "UPDATE runs SET status = 'waiting_for_decision', pause_reason = $1, \
                     pause_requested = FALSE, reserved_device_id = $2, reservation_expires_at = $3, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE($4, last_observed_screen_json), \
                     updated_at = $5 WHERE id = $6",
                )
                .bind(&reason)
                .bind(&reserved_device_id)
                .bind(expires_dt)
                .bind(&observed)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }

        self.append_event(
            run_id,
            req.run_step_id.as_deref(),
            "decision_pause_requested",
            "warning",
            &question,
            json!({
                "pause_notice": notice,
                "wait_seconds": wait_seconds,
            }),
        )
        .await?;

        let updated_run = self.get_run(run_id).await?;
        let decision = self.get_decision(&decision_id).await?;
        Ok((updated_run, decision, notice))
    }

    pub async fn list_decisions(
        &self,
        query: ListDecisionsQuery,
    ) -> Result<Vec<PendingDecision>, QueueError> {
        let limit = query.limit.unwrap_or(100).clamp(1, 500);
        match &self.db {
            DbPool::Sqlite(pool) => {
                let mut qb: QueryBuilder<'_, Sqlite> =
                    QueryBuilder::new("SELECT * FROM pending_decisions WHERE 1=1");
                if let Some(ref s) = query.status {
                    qb.push(" AND status = ").push_bind(s);
                }
                if let Some(ref r) = query.run_id {
                    qb.push(" AND run_id = ").push_bind(r);
                }
                qb.push(" ORDER BY created_at ASC, rowid ASC LIMIT ")
                    .push_bind(limit);
                let rows = qb.build().fetch_all(pool).await?;
                rows.iter().map(decision_from_sqlite_row).collect()
            }
            DbPool::Postgres(pool) => {
                let mut qb: QueryBuilder<'_, Postgres> =
                    QueryBuilder::new("SELECT * FROM pending_decisions WHERE 1=1");
                if let Some(ref s) = query.status {
                    qb.push(" AND status = ").push_bind(s);
                }
                if let Some(ref r) = query.run_id {
                    qb.push(" AND run_id = ").push_bind(r);
                }
                qb.push(" ORDER BY created_at ASC, id ASC LIMIT ")
                    .push_bind(limit);
                let rows = qb.build().fetch_all(pool).await?;
                rows.iter().map(decision_from_pg_row).collect()
            }
        }
    }

    pub async fn get_decision(&self, decision_id: &str) -> Result<PendingDecision, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query("SELECT * FROM pending_decisions WHERE id = ?")
                    .bind(decision_id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found(
                            "decision_not_found",
                            format!("Pending decision '{decision_id}' not found."),
                        )
                    })?;
                decision_from_sqlite_row(&row)
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query("SELECT * FROM pending_decisions WHERE id = $1")
                    .bind(decision_id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found(
                            "decision_not_found",
                            format!("Pending decision '{decision_id}' not found."),
                        )
                    })?;
                decision_from_pg_row(&row)
            }
        }
    }

    pub async fn answer_decision(
        &self,
        run_id: &str,
        decision_id: &str,
        req: AnswerDecisionRequest,
        user_uuid_id: Option<String>,
    ) -> Result<AnswerDecisionResult, QueueError> {
        let decision = self.get_decision(decision_id).await?;
        if decision.run_id != run_id {
            return Err(QueueError::not_found(
                "decision_not_found",
                format!("Pending decision '{decision_id}' does not belong to run '{run_id}'."),
            ));
        }
        if decision.status != "pending" {
            return Err(QueueError::conflict(
                "decision_already_resolved",
                format!(
                    "Decision '{decision_id}' is already resolved with status '{}'.",
                    decision.status
                ),
                None,
            ));
        }
        if !decision.options.is_empty()
            && !decision
                .options
                .iter()
                .any(|opt| opt.id == req.selected_option)
        {
            return Err(QueueError::bad_request(
                "invalid_decision_option",
                format!(
                    "Option '{}' is not one of the observed options for decision '{decision_id}'.",
                    req.selected_option
                ),
            ));
        }

        let control = self.get_queue_control().await?;
        if control.is_stopped {
            return Err(QueueError::conflict(
                "queue_stopped",
                "Cannot resume run while queue-wide stop is active.",
                None,
            ));
        }

        let mut req = req;
        let run = self.get_run(run_id).await?;
        if req.target_gone != Some(true)
            && let Some(verified) = self.verified_browser_resume(&run).await?
        {
            req.observed_screen = Some(verified);
        } else if req.observed_screen.is_none()
            && let Some(live) = self.observe_device_context(&run).await
        {
            req.observed_screen = Some(live.observed_screen);
        }

        let mut resume_context = if req.observed_screen.is_some()
            || decision.target_context.is_some()
            || req.target_gone == Some(true)
        {
            Some(
                self.restore_context_on_resume(
                    run_id,
                    decision.target_context.as_ref(),
                    req.observed_screen.as_ref(),
                    req.target_gone.unwrap_or(false),
                )
                .await?,
            )
        } else {
            None
        };

        if let Some(ref mut plan) = resume_context
            && plan.status == ResumeTargetStatus::NeedsRestore
            && !plan.restore_steps.is_empty()
            && let Err(reason) = self.execute_restore_steps(&run, &plan.restore_steps).await
        {
            plan.status = ResumeTargetStatus::UnreachableTarget;
            plan.reason = Some(reason);
        }

        let now = now_utc();
        let now_s = fmt_ts(now);

        let context_blocked = resume_context.as_ref().is_some_and(|plan| {
            matches!(
                plan.status,
                ResumeTargetStatus::TargetGone | ResumeTargetStatus::UnreachableTarget
            )
        });

        let applied_dt = if context_blocked { None } else { Some(now) };
        let applied_s = applied_dt.map(fmt_ts);
        let new_decision_status = if context_blocked {
            "answered"
        } else {
            "applied"
        };

        // Record supplied decision answer into run.input_payload without altering saved flows.
        let mut updated_payload = run.input_payload.clone();
        if let Some(obj) = updated_payload.as_object_mut() {
            let answers = obj
                .entry("_decision_answers".to_owned())
                .or_insert_with(|| json!({}));
            if let Some(answers_obj) = answers.as_object_mut() {
                answers_obj.insert(
                    decision_id.to_owned(),
                    json!({
                        "selected_option": req.selected_option,
                        "resolution_payload": req.resolution_payload,
                        "answer_note": req.answer_note,
                    }),
                );
            }
            if let Some(res_obj) = req.resolution_payload.as_ref().and_then(|v| v.as_object()) {
                for (k, v) in res_obj {
                    obj.insert(k.clone(), v.clone());
                }
            }
            obj.insert(
                "selected_option".to_owned(),
                Value::String(req.selected_option.clone()),
            );
        }

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE pending_decisions SET status = ?, selected_option = ?, \
                     resolution_payload_json = ?, resolved_by_user_uuid_id = ?, \
                     answer_note = ?, resolved_at = ?, applied_at = ?, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(new_decision_status)
                .bind(&req.selected_option)
                .bind(req.resolution_payload.as_ref().map(|v| v.to_string()))
                .bind(&user_uuid_id)
                .bind(&req.answer_note)
                .bind(&now_s)
                .bind(&applied_s)
                .bind(&now_s)
                .bind(decision_id)
                .execute(pool)
                .await?;

                if context_blocked {
                    let block_reason = resume_context
                        .as_ref()
                        .map(|p| match p.status {
                            ResumeTargetStatus::TargetGone => "target_gone",
                            _ => "unreachable_target",
                        })
                        .unwrap_or("unreachable_target");
                    sqlx::query(
                        "UPDATE runs SET status = 'paused', pause_reason = ?, pause_requested = 0, \
                         reserved_device_id = NULL, reservation_expires_at = NULL, \
                         claimed_by_worker = NULL, claimed_at = NULL, \
                         last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                         updated_at = ? WHERE id = ?",
                    )
                    .bind(block_reason)
                    .bind(req.observed_screen.as_ref().map(|v| v.to_string()))
                    .bind(&now_s)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                } else {
                    sqlx::query(
                        "UPDATE runs SET status = 'queued', pause_reason = NULL, pause_requested = 0, \
                         reserved_device_id = NULL, reservation_expires_at = NULL, \
                         claimed_by_worker = NULL, claimed_at = NULL, \
                         input_payload_json = ?, \
                         last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                         updated_at = ? WHERE id = ?",
                    )
                    .bind(updated_payload.to_string())
                    .bind(req.observed_screen.as_ref().map(|v| v.to_string()))
                    .bind(&now_s)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE pending_decisions SET status = $1, selected_option = $2, \
                     resolution_payload_json = $3, resolved_by_user_uuid_id = $4, \
                     answer_note = $5, resolved_at = $6, applied_at = $7, updated_at = $6 \
                     WHERE id = $8",
                )
                .bind(new_decision_status)
                .bind(&req.selected_option)
                .bind(&req.resolution_payload)
                .bind(&user_uuid_id)
                .bind(&req.answer_note)
                .bind(now)
                .bind(applied_dt)
                .bind(decision_id)
                .execute(pool)
                .await?;

                if context_blocked {
                    let block_reason = resume_context
                        .as_ref()
                        .map(|p| match p.status {
                            ResumeTargetStatus::TargetGone => "target_gone",
                            _ => "unreachable_target",
                        })
                        .unwrap_or("unreachable_target");
                    sqlx::query(
                        "UPDATE runs SET status = 'paused', pause_reason = $1, pause_requested = FALSE, \
                         reserved_device_id = NULL, reservation_expires_at = NULL, \
                         claimed_by_worker = NULL, claimed_at = NULL, \
                         last_observed_screen_json = COALESCE($2, last_observed_screen_json), \
                         updated_at = $3 WHERE id = $4",
                    )
                    .bind(block_reason)
                    .bind(&req.observed_screen)
                    .bind(now)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                } else {
                    sqlx::query(
                        "UPDATE runs SET status = 'queued', pause_reason = NULL, pause_requested = FALSE, \
                         reserved_device_id = NULL, reservation_expires_at = NULL, \
                         claimed_by_worker = NULL, claimed_at = NULL, \
                         input_payload_json = $1, \
                         last_observed_screen_json = COALESCE($2, last_observed_screen_json), \
                         updated_at = $3 WHERE id = $4",
                    )
                    .bind(&updated_payload)
                    .bind(&req.observed_screen)
                    .bind(now)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
                }
            }
        }

        // One-run correction strictly never edits saved_flows, flow_steps, or trains a model.
        self.append_event(
            run_id,
            decision.run_step_id.as_deref(),
            "decision_answered",
            "info",
            &format!(
                "Caller answered decision '{decision_id}' with option '{}'. Saved flow unchanged.",
                req.selected_option
            ),
            json!({
                "decision_id": decision_id,
                "selected_option": req.selected_option,
                "context_blocked": context_blocked,
                "resume_context": resume_context,
            }),
        )
        .await?;

        Ok(AnswerDecisionResult {
            decision: self.get_decision(decision_id).await?,
            run: self.get_run(run_id).await?,
            resume_context,
        })
    }

    pub async fn release_expired_reservations(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>, QueueError> {
        let control = self.get_queue_control().await?;
        // Queue-wide stop blocks timeout recovery and device release.
        if control.is_stopped {
            return Ok(Vec::new());
        }

        let now_s = fmt_ts(now);
        let expired_runs: Vec<(String, String)> = match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT id, reserved_device_id FROM runs \
                     WHERE status = 'waiting_for_decision' \
                     AND reserved_device_id IS NOT NULL \
                     AND reservation_expires_at IS NOT NULL \
                     AND reservation_expires_at <= ?",
                )
                .bind(&now_s)
                .fetch_all(pool)
                .await?;
                let mut out = Vec::new();
                for row in rows {
                    out.push((
                        row.try_get::<String, _>("id")?,
                        row.try_get::<String, _>("reserved_device_id")?,
                    ));
                }
                out
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    "SELECT id, reserved_device_id FROM runs \
                     WHERE status = 'waiting_for_decision' \
                     AND reserved_device_id IS NOT NULL \
                     AND reservation_expires_at IS NOT NULL \
                     AND reservation_expires_at <= $1",
                )
                .bind(now)
                .fetch_all(pool)
                .await?;
                let mut out = Vec::new();
                for row in rows {
                    out.push((
                        row.try_get::<String, _>("id")?,
                        row.try_get::<String, _>("reserved_device_id")?,
                    ));
                }
                out
            }
        };

        let mut released_run_ids = Vec::new();
        for (run_id, device_id) in expired_runs {
            match &self.db {
                DbPool::Sqlite(pool) => {
                    sqlx::query(
                        "UPDATE runs SET reserved_device_id = NULL, reservation_expires_at = NULL, \
                         updated_at = ? WHERE id = ? AND status = 'waiting_for_decision'",
                    )
                    .bind(&now_s)
                    .bind(&run_id)
                    .execute(pool)
                    .await?;
                }
                DbPool::Postgres(pool) => {
                    sqlx::query(
                        "UPDATE runs SET reserved_device_id = NULL, reservation_expires_at = NULL, \
                         updated_at = $1 WHERE id = $2 AND status = 'waiting_for_decision'",
                    )
                    .bind(now)
                    .bind(&run_id)
                    .execute(pool)
                    .await?;
                }
            }

            // Decision row and run progress remain intact!
            self.append_event(
                &run_id,
                None,
                "decision_reservation_expired",
                "warning",
                "Decision reservation expired; device released while preserving pending decision and run progress.",
                json!({ "released_device_id": device_id }),
            )
            .await?;

            released_run_ids.push(run_id);
        }

        Ok(released_run_ids)
    }

    // -------------------------------------------------------------------------
    // A9.3: Process context restoration on resume
    // -------------------------------------------------------------------------

    pub async fn restore_context_on_resume(
        &self,
        run_id: &str,
        target_context: Option<&Value>,
        observed_screen: Option<&Value>,
        target_gone_hint: bool,
    ) -> Result<ResumeContextPlan, QueueError> {
        let run = self.get_run(run_id).await?;
        let current_screen_id = extract_screen_id(observed_screen)
            .or_else(|| extract_screen_id(run.last_observed_screen.as_ref()));
        let target_screen_id = target_context
            .and_then(|c| c.get("screen_id"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let package_name = target_context
            .and_then(|c| c.get("app").or_else(|| c.get("package_name")))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| extract_package_name(observed_screen))
            .or(run.current_app.clone());

        let observed_gone = target_gone_hint
            || observed_screen
                .and_then(|v| v.as_object())
                .is_some_and(|obj| {
                    obj.get("target_exists").and_then(|v| v.as_bool()) == Some(false)
                        || obj.get("target_gone").and_then(|v| v.as_bool()) == Some(true)
                        || obj.get("target_state").and_then(|v| v.as_str()) == Some("gone")
                });

        if observed_gone {
            return Ok(ResumeContextPlan {
                status: ResumeTargetStatus::TargetGone,
                current_screen_id,
                target_screen_id,
                restore_steps: Vec::new(),
                reason: Some("Target is definitively gone or no longer exists.".to_owned()),
                verified_account: None,
                reverified_screen: observed_screen.is_some(),
            });
        }

        let Some(ref target_sid) = target_screen_id else {
            return Ok(ResumeContextPlan {
                status: ResumeTargetStatus::Ready,
                current_screen_id,
                target_screen_id: None,
                restore_steps: Vec::new(),
                reason: None,
                verified_account: None,
                reverified_screen: observed_screen.is_some(),
            });
        };

        if current_screen_id.as_deref() == Some(target_sid.as_str()) {
            return Ok(ResumeContextPlan {
                status: ResumeTargetStatus::Ready,
                current_screen_id,
                target_screen_id,
                restore_steps: Vec::new(),
                reason: None,
                verified_account: None,
                reverified_screen: true,
            });
        }

        // Try restoring via the known recorded_transitions graph first.
        if let (Some(curr_sid), Some(pkg)) = (current_screen_id.as_deref(), package_name.as_deref())
        {
            let mut edges = self.load_transitions_for_package(pkg).await?;
            if browser_origin(Some(pkg)) {
                edges.retain(|e| browser_replay_allowed(&e.action_type, &e.selector));
            }
            if let Some(steps) = find_graph_restore_path(&edges, curr_sid, target_sid)
                && !steps.is_empty()
            {
                return Ok(ResumeContextPlan {
                    status: ResumeTargetStatus::NeedsRestore,
                    current_screen_id,
                    target_screen_id,
                    restore_steps: steps,
                    reason: Some(
                        "Screen changed; restore context using known transition graph.".to_owned(),
                    ),
                    verified_account: None,
                    reverified_screen: true,
                });
            }
        }

        // Fallback: replay repeatable recorded steps leading to the target screen.
        let run_steps = self.get_run_steps(run_id).await?;
        let repeatable_steps: Vec<RestoreStep> = run_steps
            .into_iter()
            .filter(|s| s.repeatable && s.intent.is_some())
            .map(|s| {
                let intent = s.intent.unwrap_or_else(|| json!({}));
                let action_type = intent
                    .get("action_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("replay_step")
                    .to_owned();
                let selector = intent.get("selector").cloned().unwrap_or_else(|| json!({}));
                RestoreStep {
                    source: "recorded_step".to_owned(),
                    action_type,
                    selector,
                    from_screen_id: None,
                    to_screen_id: s.screen_id,
                    repeatable: true,
                }
            })
            .filter(|step| {
                !browser_origin(package_name.as_deref())
                    || browser_replay_allowed(&step.action_type, &step.selector)
            })
            .collect();

        if repeatable_steps
            .iter()
            .any(|s| s.to_screen_id.as_deref() == Some(target_sid.as_str()))
        {
            return Ok(ResumeContextPlan {
                status: ResumeTargetStatus::NeedsRestore,
                current_screen_id,
                target_screen_id,
                restore_steps: repeatable_steps,
                reason: Some(
                    "Screen changed; restore context using repeatable recorded steps.".to_owned(),
                ),
                verified_account: None,
                reverified_screen: true,
            });
        }

        Ok(ResumeContextPlan {
            status: ResumeTargetStatus::UnreachableTarget,
            current_screen_id,
            target_screen_id,
            restore_steps: Vec::new(),
            reason: Some(
                "Target screen is currently unreachable from observed screen via known graph or repeatable steps."
                    .to_owned(),
            ),
            verified_account: None,
            reverified_screen: observed_screen.is_some(),
        })
    }

    async fn load_transitions_for_package(
        &self,
        package_name: &str,
    ) -> Result<Vec<TransitionEdge>, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT from_screen_id, to_screen_id, action_type, selector_json \
                     FROM recorded_transitions WHERE package_name = ? AND (? = 0 OR (repeatable = 1 AND is_dangerous = 0))",
                )
                .bind(package_name).bind(browser_origin(Some(package_name)))
                .fetch_all(pool)
                .await?;
                let mut edges = Vec::with_capacity(rows.len());
                for row in rows {
                    let sel_raw: String = row.try_get("selector_json")?;
                    edges.push(TransitionEdge {
                        from_screen_id: row.try_get("from_screen_id")?,
                        to_screen_id: row.try_get("to_screen_id")?,
                        action_type: row.try_get("action_type")?,
                        selector: parse_json_or_default(&sel_raw, json!({})),
                    });
                }
                Ok(edges)
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    "SELECT from_screen_id, to_screen_id, action_type, selector_json \
                     FROM recorded_transitions WHERE package_name = $1 AND (NOT $2 OR (repeatable AND NOT is_dangerous))",
                )
                .bind(package_name).bind(browser_origin(Some(package_name)))
                .fetch_all(pool)
                .await?;
                let mut edges = Vec::with_capacity(rows.len());
                for row in rows {
                    edges.push(TransitionEdge {
                        from_screen_id: row.try_get("from_screen_id")?,
                        to_screen_id: row.try_get("to_screen_id")?,
                        action_type: row.try_get("action_type")?,
                        selector: row.try_get("selector_json")?,
                    });
                }
                Ok(edges)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Explicit resume, cancel, force-stop, reprioritize, orphan recovery
    // -------------------------------------------------------------------------

    pub async fn resume_run(
        &self,
        run_id: &str,
        mut req: ResumeRunRequest,
    ) -> Result<ResumeRunResult, QueueError> {
        let run = self.get_run(run_id).await?;
        if !run.status.can_resume() {
            return Err(QueueError::conflict(
                "run_not_resumable",
                format!("Run in status '{}' cannot be resumed.", run.status.as_str()),
                None,
            ));
        }

        let control = self.get_queue_control().await?;
        if control.is_stopped {
            return Err(QueueError::conflict(
                "queue_stopped",
                "Cannot resume run while queue-wide stop is active.",
                None,
            ));
        }

        if req.target_gone != Some(true)
            && let Some(verified) = self.verified_browser_resume(&run).await?
        {
            req.observed_screen = Some(verified);
            req.sign_in_detected = Some(false);
        } else if self.devices.is_some()
            && (req.observed_screen.is_none()
                || (run.status == RunStatus::WaitingForSignIn && req.sign_in_detected.is_none()))
            && let Some(live) = self.observe_device_context(&run).await
        {
            if req.sign_in_detected.is_none() && live.sign_in_detected {
                req.sign_in_detected = Some(true);
            }
            if req.observed_screen.is_none() {
                req.observed_screen = Some(live.observed_screen);
            }
        }

        let mut verified_account: Option<bool> = None;

        // A3: Re-verify sign-in resolution and optional account check before returning control.
        if run.status == RunStatus::WaitingForSignIn {
            if req.sign_in_detected == Some(true) {
                self.append_event(
                    run_id,
                    None,
                    "sign_in_still_required",
                    "warning",
                    "Resume rejected because sign-in/verification screen is still active.",
                    json!({}),
                )
                .await?;
                return Err(QueueError::conflict(
                    "sign_in_still_required",
                    "Sign-in or verification is still required on the device.",
                    Some(json!({
                        "status": ResumeTargetStatus::SignInStillRequired,
                    })),
                ));
            }
            if let Some(ref spec) = run.account_check
                && spec.required
            {
                if let Err(err_msg) = verify_account_condition(spec, &req) {
                    self.append_event(
                        run_id,
                        None,
                        "account_check_failed",
                        "warning",
                        &err_msg,
                        json!({}),
                    )
                    .await?;
                    return Err(QueueError::conflict(
                        "account_check_failed",
                        err_msg,
                        Some(json!({
                            "status": ResumeTargetStatus::AccountMismatch,
                        })),
                    ));
                }
                verified_account = Some(true);
            }
        }

        if run.status == RunStatus::PausedUnknownOutcome
            && req.acknowledge_unknown_outcome != Some(true)
        {
            return Err(QueueError::conflict(
                "unknown_outcome_ack_required",
                "Explicit acknowledge_unknown_outcome=true is required to resume a run with an unknown external-effect outcome.",
                None,
            ));
        }

        let mut resume_context = None;
        if req.observed_screen.is_some()
            || req.target_context.is_some()
            || req.target_gone == Some(true)
        {
            let mut plan = self
                .restore_context_on_resume(
                    run_id,
                    req.target_context.as_ref(),
                    req.observed_screen.as_ref(),
                    req.target_gone.unwrap_or(false),
                )
                .await?;
            plan.verified_account = verified_account;
            if plan.status == ResumeTargetStatus::NeedsRestore
                && !plan.restore_steps.is_empty()
                && let Err(reason) = self.execute_restore_steps(&run, &plan.restore_steps).await
            {
                plan.status = ResumeTargetStatus::UnreachableTarget;
                plan.reason = Some(reason);
            }
            if matches!(
                plan.status,
                ResumeTargetStatus::TargetGone | ResumeTargetStatus::UnreachableTarget
            ) {
                return Err(QueueError::conflict(
                    match plan.status {
                        ResumeTargetStatus::TargetGone => "target_gone",
                        _ => "unreachable_target",
                    },
                    plan.reason
                        .clone()
                        .unwrap_or_else(|| "Target context cannot be restored.".to_owned()),
                    Some(serde_json::to_value(&plan).unwrap_or_else(|_| json!({}))),
                ));
            }
            resume_context = Some(plan);
        }

        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'queued', pause_reason = NULL, pause_requested = 0, \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE(?, last_observed_screen_json), \
                     updated_at = ? WHERE id = ?",
                )
                .bind(req.observed_screen.as_ref().map(|v| v.to_string()))
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = 'queued', pause_reason = NULL, pause_requested = FALSE, \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, \
                     last_observed_screen_json = COALESCE($1, last_observed_screen_json), \
                     updated_at = $2 WHERE id = $3",
                )
                .bind(&req.observed_screen)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }

        self.append_event(
            run_id,
            None,
            "run_resumed",
            "info",
            "Run explicitly resumed via API.",
            json!({
                "previous_status": run.status.as_str(),
                "verified_account": verified_account,
                "notes": req.notes,
                "resume_context": resume_context,
            }),
        )
        .await?;

        Ok(ResumeRunResult {
            run: self.get_run(run_id).await?,
            resume_context,
        })
    }

    pub async fn cancel_run(
        &self,
        run_id: &str,
        reason: Option<String>,
    ) -> Result<Run, QueueError> {
        self.terminate_run(run_id, RunStatus::Cancelled, "cancelled_by_caller", reason)
            .await
    }

    pub async fn force_stop_run(
        &self,
        run_id: &str,
        reason: Option<String>,
    ) -> Result<Run, QueueError> {
        self.terminate_run(
            run_id,
            RunStatus::Stopped,
            "force_stopped_by_caller",
            reason,
        )
        .await
    }

    async fn terminate_run(
        &self,
        run_id: &str,
        target_status: RunStatus,
        default_reason: &str,
        reason: Option<String>,
    ) -> Result<Run, QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status.is_terminal() {
            return Err(QueueError::conflict(
                "run_terminal",
                format!(
                    "Run is already in terminal status '{}'.",
                    run.status.as_str()
                ),
                None,
            ));
        }

        let safe_reason = reason
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_reason.to_owned());
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = ?, pause_reason = ?, pause_requested = 0, \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, finished_at = ?, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(target_status.as_str())
                .bind(&safe_reason)
                .bind(&now_s)
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;

                sqlx::query(
                    "UPDATE pending_decisions SET status = 'cancelled', resolved_at = ?, updated_at = ? \
                     WHERE run_id = ? AND status = 'pending'",
                )
                .bind(&now_s)
                .bind(&now_s)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE runs SET status = $1, pause_reason = $2, pause_requested = FALSE, \
                     reserved_device_id = NULL, reservation_expires_at = NULL, \
                     claimed_by_worker = NULL, claimed_at = NULL, finished_at = $3, updated_at = $3 \
                     WHERE id = $4",
                )
                .bind(target_status.as_str())
                .bind(&safe_reason)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;

                sqlx::query(
                    "UPDATE pending_decisions SET status = 'cancelled', resolved_at = $1, updated_at = $1 \
                     WHERE run_id = $2 AND status = 'pending'",
                )
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }

        self.append_event(
            run_id,
            None,
            if target_status == RunStatus::Cancelled {
                "run_cancelled"
            } else {
                "run_force_stopped"
            },
            "warning",
            &format!(
                "Run transitioned to '{}' and device released.",
                target_status.as_str()
            ),
            json!({ "reason": safe_reason }),
        )
        .await?;

        self.get_run(run_id).await
    }

    pub async fn reprioritize_run(&self, run_id: &str, priority: i64) -> Result<Run, QueueError> {
        let run = self.get_run(run_id).await?;
        if run.status.is_terminal() {
            return Err(QueueError::conflict(
                "run_terminal",
                "Cannot reprioritize a terminal run.",
                None,
            ));
        }

        let now = now_utc();
        let now_s = fmt_ts(now);
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query("UPDATE runs SET priority = ?, updated_at = ? WHERE id = ?")
                    .bind(priority)
                    .bind(&now_s)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query("UPDATE runs SET priority = $1, updated_at = $2 WHERE id = $3")
                    .bind(priority as i32)
                    .bind(now)
                    .bind(run_id)
                    .execute(pool)
                    .await?;
            }
        }

        self.append_event(
            run_id,
            None,
            "run_reprioritized",
            "info",
            &format!(
                "Run priority updated from {} to {priority} (non-preemptive).",
                run.priority
            ),
            json!({ "old_priority": run.priority, "new_priority": priority }),
        )
        .await?;

        self.get_run(run_id).await
    }

    pub async fn recover_orphans(
        &self,
        stale_before: DateTime<Utc>,
    ) -> Result<Vec<String>, QueueError> {
        let orphan_ids: Vec<String> = match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT id, heartbeat_at, updated_at, started_at, claimed_at, created_at \
                     FROM runs WHERE NOT is_external AND status = 'running'",
                )
                .fetch_all(pool)
                .await?;

                let mut ids = Vec::new();
                for row in rows {
                    let id: String = row.try_get("id")?;
                    let heartbeat_at: Option<String> = row.try_get("heartbeat_at")?;
                    let is_orphan = match heartbeat_at.as_deref().and_then(parse_ts) {
                        Some(hb) => hb <= stale_before,
                        None => {
                            let updated_at: Option<String> = row.try_get("updated_at")?;
                            let started_at: Option<String> = row.try_get("started_at")?;
                            let claimed_at: Option<String> = row.try_get("claimed_at")?;
                            let created_at: Option<String> = row.try_get("created_at")?;
                            let reference = updated_at
                                .as_deref()
                                .and_then(parse_ts)
                                .or_else(|| started_at.as_deref().and_then(parse_ts))
                                .or_else(|| claimed_at.as_deref().and_then(parse_ts))
                                .or_else(|| created_at.as_deref().and_then(parse_ts));
                            reference.is_some_and(|ts| ts <= stale_before)
                        }
                    };
                    if is_orphan {
                        ids.push(id);
                    }
                }
                ids
            }
            DbPool::Postgres(pool) => {
                sqlx::query_scalar(
                    "SELECT id FROM runs WHERE NOT is_external AND status = 'running' AND ( \
                        (heartbeat_at IS NOT NULL AND heartbeat_at <= $1) \
                        OR (heartbeat_at IS NULL AND COALESCE(updated_at, started_at, claimed_at, created_at) <= $1) \
                     )",
                )
                .bind(stale_before)
                .fetch_all(pool)
                .await?
            }
        };

        let mut recovered = Vec::new();
        for run_id in orphan_ids {
            self.handle_disconnect(&run_id, "worker_orphan_detected", None)
                .await?;
            recovered.push(run_id);
        }
        Ok(recovered)
    }

    // -------------------------------------------------------------------------
    // Events
    // -------------------------------------------------------------------------

    pub async fn append_event(
        &self,
        run_id: &str,
        run_step_id: Option<&str>,
        event_type: &str,
        severity: &str,
        message: &str,
        payload: Value,
    ) -> Result<RunEvent, QueueError> {
        let id = new_id();
        let now = now_utc();
        let now_s = fmt_ts(now);
        let safe_message = redact_pii_string(message, &self.redactor);
        let safe_payload = redact_feedback_value(&payload, &self.redactor, &mut Vec::new(), "");

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO run_events (id, run_id, run_step_id, event_type, severity, message, payload_json, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(run_id)
                .bind(run_step_id)
                .bind(event_type)
                .bind(severity)
                .bind(&safe_message)
                .bind(safe_payload.to_string())
                .bind(&now_s)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO run_events (id, run_id, run_step_id, event_type, severity, message, payload_json, created_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                )
                .bind(&id)
                .bind(run_id)
                .bind(run_step_id)
                .bind(event_type)
                .bind(severity)
                .bind(&safe_message)
                .bind(&safe_payload)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        let event = RunEvent {
            id,
            run_id: run_id.to_owned(),
            run_step_id: run_step_id.map(ToOwned::to_owned),
            event_type: event_type.to_owned(),
            severity: severity.to_owned(),
            message: safe_message,
            payload: safe_payload,
            created_at: now_s,
        };

        if let Some(ref tx) = self.event_tx
            && let Ok(val) = serde_json::to_value(&event)
        {
            let _ = tx.send(val);
        }

        Ok(event)
    }

    // A caller's cached observation cannot prove that a live browser prompt was cleared.
    async fn verified_browser_resume(&self, run: &Run) -> Result<Option<Value>, QueueError> {
        if !run
            .reserved_device_id
            .as_deref()
            .or(run.device_id.as_deref())
            .is_some_and(is_browser)
        {
            return Ok(None);
        }
        let live = self.observe_device_context(run).await.ok_or_else(|| {
            QueueError::conflict(
                "browser_unavailable",
                "Cannot verify the current browser screen.",
                None,
            )
        })?;
        if live.sign_in_detected {
            return Err(QueueError::conflict(
                "sign_in_still_required",
                "Complete verification in the browser before resuming.",
                None,
            ));
        }
        if live.observed_screen["gate"] == "waiting_for_decision" {
            return Err(QueueError::conflict(
                "browser_decision_required",
                "Resolve the visible browser prompt before resuming.",
                None,
            ));
        }
        Ok(Some(live.observed_screen))
    }

    async fn observe_device_context(&self, run: &Run) -> Option<ObservedDeviceSnapshot> {
        let devices = self.devices.as_ref()?;
        let device_id = run
            .reserved_device_id
            .as_deref()
            .or(run.device_id.as_deref())?;

        if is_browser(device_id) {
            let snap = devices
                .capture_screen_snapshot(device_id, None)
                .await
                .ok()??;
            let ui_text = snap
                .elements
                .iter()
                .filter_map(|e| e.text.as_deref().or(e.content_desc.as_deref()))
                .collect::<Vec<_>>()
                .join(" ");
            let (fingerprint, _) = compute_screen_fingerprint(&snap);
            let screen_id = RecordingService::new(self.db.clone())
                .list_screens(Some(&snap.package_name))
                .await
                .ok()
                .and_then(|screens| match_screen(&snap, &screens))
                .map(|m| m.screen.id);
            return Some(ObservedDeviceSnapshot {
                sign_in_detected: snap.metadata["gate"] == "waiting_for_sign_in",
                observed_screen: json!({"package_name":snap.package_name, "screen_id":screen_id,"fingerprint":fingerprint,"ui_text":ui_text,"gate":snap.metadata["gate"]}),
            });
        }
        let action_req = DeviceActionRequest {
            run_id: None,
            step_name: None,
            metadata: None,
            redact_input: false,
            action: AdbAction::DumpHierarchy,
            package_name: run.current_app.clone(),
            from_screen: None,
            to_screen: None,
            from_screen_id: None,
            to_screen_id: None,
            selector: None,
        };
        let result = devices
            .execute_device_action(device_id, &action_req)
            .await
            .ok()?;
        let xml = result.output.hierarchy_xml?;
        let pkg = extract_xml_package_name(&xml)
            .or_else(|| run.current_app.clone())
            .unwrap_or_else(|| "android.system".to_owned());
        let elements = parse_elements_from_xml(&xml);
        let ui_text = elements
            .iter()
            .flat_map(|el| {
                [
                    el.text.as_deref(),
                    el.content_desc.as_deref(),
                    el.resource_id.as_deref(),
                ]
            })
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let sign_in_detected = hierarchy_looks_like_sign_in(&xml, &ui_text);

        let snap = ScreenSnapshot {
            package_name: pkg.clone(),
            activity_name: None,
            title: None,
            hierarchy_xml: Some(xml.clone()),
            elements,
            app_version: None,
            android_version: None,
            device_id: Some(device_id.to_owned()),
            metadata: json!({ "source": "resume_observation" }),
        };
        let (fingerprint, _) = compute_screen_fingerprint(&snap);
        let matched_screen_id = RecordingService::new(self.db.clone())
            .list_screens(Some(&pkg))
            .await
            .ok()
            .and_then(|candidates| match_screen(&snap, &candidates))
            .map(|m| m.screen.id);

        Some(ObservedDeviceSnapshot {
            sign_in_detected,
            observed_screen: json!({
                "package_name": pkg,
                "screen_id": matched_screen_id,
                "fingerprint": fingerprint,
                "ui_text": ui_text,
            }),
        })
    }

    async fn execute_restore_steps(&self, run: &Run, steps: &[RestoreStep]) -> Result<(), String> {
        let Some(devices) = self.devices.as_ref() else {
            return Ok(());
        };
        let Some(device_id) = run
            .reserved_device_id
            .as_deref()
            .or(run.device_id.as_deref())
        else {
            return Ok(());
        };

        for step in steps {
            if is_browser(device_id) {
                let package = run
                    .current_app
                    .as_deref()
                    .ok_or_else(|| "Missing browser origin".to_owned())?;
                let (action, params) = if step.action_type == "launch_app" {
                    ("navigate", json!({"url": package}))
                } else {
                    (
                        step.action_type.as_str(),
                        json!({"expected_origin":package}),
                    )
                };
                devices
                    .browser_action(device_id, action, &step.selector, &params)
                    .await
                    .map_err(|e| e.to_string())?;
                continue;
            }
            if let Some(action) = restore_step_to_adb_action(step, run.current_app.as_deref()) {
                let req = DeviceActionRequest {
                    run_id: None,
                    step_name: None,
                    metadata: None,
                    redact_input: false,
                    action,
                    package_name: run.current_app.clone(),
                    from_screen: None,
                    to_screen: step.to_screen_id.as_ref().map(|_| ScreenSnapshot {
                        package_name: run
                            .current_app
                            .clone()
                            .unwrap_or_else(|| "android.system".to_owned()),
                        activity_name: None,
                        title: None,
                        hierarchy_xml: None,
                        elements: Vec::new(),
                        app_version: None,
                        android_version: None,
                        device_id: Some(device_id.to_owned()),
                        metadata: json!({ "restore_step": true }),
                    }),
                    from_screen_id: step.from_screen_id.clone(),
                    to_screen_id: step.to_screen_id.clone(),
                    selector: Some(step.selector.clone()),
                };
                if let Err(err) = devices.execute_device_action(device_id, &req).await {
                    logs::warning(
                        "queue.restore",
                        &format!(
                            "Restore step '{}' failed on device '{device_id}': {err}",
                            step.action_type
                        ),
                    );
                    return Err(format!(
                        "Context restoration step '{}' failed on device '{device_id}': {err}",
                        step.action_type
                    ));
                }
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Named input sets CRUD
    // -------------------------------------------------------------------------

    pub async fn create_input_set(
        &self,
        req: CreateInputSetRequest,
        user_uuid_id: Option<String>,
    ) -> Result<InputSet, QueueError> {
        let name = req.name.trim().to_owned();
        if name.is_empty() {
            return Err(QueueError::bad_request(
                "invalid_input_set_name",
                "Input set name must not be empty.",
            ));
        }
        if !req.values.is_object() {
            return Err(QueueError::bad_request(
                "invalid_input_set_values",
                "Input set values must be a JSON object.",
            ));
        }

        // Verify flow exists.
        let _ = self.load_flow_meta(&req.flow_id).await?;

        let id = new_id();
        let now = now_utc();
        let now_s = fmt_ts(now);

        let res: Result<(), sqlx::Error> = match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO input_sets (id, user_uuid_id, flow_id, name, values_json, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&user_uuid_id)
                .bind(&req.flow_id)
                .bind(&name)
                .bind(req.values.to_string())
                .bind(&now_s)
                .bind(&now_s)
                .execute(pool)
                .await
                .map(|_| ())
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO input_sets (id, user_uuid_id, flow_id, name, values_json, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $6)",
                )
                .bind(&id)
                .bind(&user_uuid_id)
                .bind(&req.flow_id)
                .bind(&name)
                .bind(&req.values)
                .bind(now)
                .execute(pool)
                .await
                .map(|_| ())
            }
        };

        if let Err(err) = res {
            let msg = err.to_string().to_ascii_lowercase();
            if msg.contains("unique") || msg.contains("duplicate") {
                return Err(QueueError::conflict(
                    "input_set_exists",
                    format!(
                        "Input set '{name}' already exists for flow '{}'.",
                        req.flow_id
                    ),
                    None,
                ));
            }
            return Err(QueueError::from(err));
        }

        self.get_input_set(&id).await
    }

    pub async fn list_input_sets(
        &self,
        query: ListInputSetsQuery,
    ) -> Result<Vec<InputSet>, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = if let Some(ref flow_id) = query.flow_id {
                    sqlx::query("SELECT * FROM input_sets WHERE flow_id = ? ORDER BY name ASC")
                        .bind(flow_id)
                        .fetch_all(pool)
                        .await?
                } else {
                    sqlx::query("SELECT * FROM input_sets ORDER BY created_at DESC")
                        .fetch_all(pool)
                        .await?
                };
                rows.iter().map(input_set_from_sqlite_row).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = if let Some(ref flow_id) = query.flow_id {
                    sqlx::query("SELECT * FROM input_sets WHERE flow_id = $1 ORDER BY name ASC")
                        .bind(flow_id)
                        .fetch_all(pool)
                        .await?
                } else {
                    sqlx::query("SELECT * FROM input_sets ORDER BY created_at DESC")
                        .fetch_all(pool)
                        .await?
                };
                rows.iter().map(input_set_from_pg_row).collect()
            }
        }
    }

    pub async fn get_input_set(&self, id: &str) -> Result<InputSet, QueueError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query("SELECT * FROM input_sets WHERE id = ?")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found(
                            "input_set_not_found",
                            format!("Input set '{id}' not found."),
                        )
                    })?;
                input_set_from_sqlite_row(&row)
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query("SELECT * FROM input_sets WHERE id = $1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?
                    .ok_or_else(|| {
                        QueueError::not_found(
                            "input_set_not_found",
                            format!("Input set '{id}' not found."),
                        )
                    })?;
                input_set_from_pg_row(&row)
            }
        }
    }

    pub async fn update_input_set(
        &self,
        id: &str,
        req: UpdateInputSetRequest,
    ) -> Result<InputSet, QueueError> {
        let existing = self.get_input_set(id).await?;
        let new_name = match req.name {
            Some(n) => {
                let trimmed = n.trim().to_owned();
                if trimmed.is_empty() {
                    return Err(QueueError::bad_request(
                        "invalid_input_set_name",
                        "Input set name must not be empty.",
                    ));
                }
                trimmed
            }
            None => existing.name,
        };
        let new_values = match req.values {
            Some(v) => {
                if !v.is_object() {
                    return Err(QueueError::bad_request(
                        "invalid_input_set_values",
                        "Input set values must be a JSON object.",
                    ));
                }
                v
            }
            None => existing.values,
        };
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE input_sets SET name = ?, values_json = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&new_name)
                .bind(new_values.to_string())
                .bind(&now_s)
                .bind(id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE input_sets SET name = $1, values_json = $2, updated_at = $3 WHERE id = $4",
                )
                .bind(&new_name)
                .bind(&new_values)
                .bind(now)
                .bind(id)
                .execute(pool)
                .await?;
            }
        }

        self.get_input_set(id).await
    }

    pub async fn delete_input_set(&self, id: &str) -> Result<(), QueueError> {
        let _ = self.get_input_set(id).await?;
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query("DELETE FROM input_sets WHERE id = ?")
                    .bind(id)
                    .execute(pool)
                    .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query("DELETE FROM input_sets WHERE id = $1")
                    .bind(id)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // A8: Bounded, privacy-redacted feedback submission
    // -------------------------------------------------------------------------

    pub async fn submit_feedback(
        &self,
        req: SubmitFeedbackRequest,
        user_uuid_id: Option<String>,
    ) -> Result<FeedbackSubmission, QueueError> {
        let category = req.category.trim().to_ascii_lowercase();
        if category.is_empty()
            || category.len() > MAX_FEEDBACK_CATEGORY_LEN
            || !ALLOWED_FEEDBACK_CATEGORIES.contains(&category.as_str())
        {
            return Err(QueueError::bad_request(
                "invalid_feedback_category",
                format!(
                    "category must be one of: {}.",
                    ALLOWED_FEEDBACK_CATEGORIES.join(", ")
                ),
            ));
        }

        if let Some(r) = req.rating
            && !(1..=5).contains(&r)
        {
            return Err(QueueError::bad_request(
                "invalid_feedback_rating",
                "rating must be between 1 and 5.",
            ));
        }

        let comment_trimmed = req.comment.trim();
        if comment_trimmed.is_empty() || comment_trimmed.len() > MAX_FEEDBACK_COMMENT_LEN {
            return Err(QueueError::bad_request(
                "invalid_feedback_comment",
                format!("comment must be between 1 and {MAX_FEEDBACK_COMMENT_LEN} characters."),
            ));
        }

        if req.labels.len() > MAX_FEEDBACK_LABELS {
            return Err(QueueError::bad_request(
                "too_many_feedback_labels",
                format!("labels must contain at most {MAX_FEEDBACK_LABELS} items."),
            ));
        }

        let mut clean_labels = Vec::with_capacity(req.labels.len());
        for label in req.labels {
            let trimmed = label.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_FEEDBACK_LABEL_LEN {
                return Err(QueueError::bad_request(
                    "invalid_feedback_label",
                    format!(
                        "each label must be between 1 and {MAX_FEEDBACK_LABEL_LEN} characters."
                    ),
                ));
            }
            clean_labels.push(trimmed.to_owned());
        }

        let raw_context = req.context.unwrap_or_else(|| json!({}));
        if !raw_context.is_object() {
            return Err(QueueError::bad_request(
                "invalid_feedback_context",
                "context must be a JSON object.",
            ));
        }
        let serialized_len = serde_json::to_vec(&raw_context)
            .map(|b| b.len())
            .unwrap_or(usize::MAX);
        if serialized_len > MAX_FEEDBACK_CONTEXT_BYTES
            || json_depth(&raw_context) > MAX_FEEDBACK_CONTEXT_DEPTH
        {
            return Err(QueueError::bad_request(
                "feedback_context_too_large",
                format!(
                    "context must be at most {MAX_FEEDBACK_CONTEXT_BYTES} bytes and depth {MAX_FEEDBACK_CONTEXT_DEPTH}."
                ),
            ));
        }

        // Gather secret input values from the referenced run/flow so they are stripped too.
        let mut secret_values = Vec::new();
        let mut effective_flow_id = req.flow_id.clone();
        if let Some(ref run_id) = req.run_id {
            let run = self.get_run(run_id).await?;
            if effective_flow_id.is_none() {
                effective_flow_id = run.flow_id.clone();
            }
            if let Some(ref flow_id) = run.flow_id
                && let Ok(defs) = self.load_flow_inputs(flow_id).await
                && let Some(payload_obj) = run.input_payload.as_object()
            {
                for def in defs {
                    if def.is_secret
                        && let Some(val) = payload_obj.get(&def.input_key)
                    {
                        collect_secret_values(val, &mut secret_values);
                    }
                }
            }
            if let Some(payload_obj) = run.input_payload.as_object() {
                for (k, v) in payload_obj {
                    if is_private_feedback_key(k) {
                        collect_secret_values(v, &mut secret_values);
                    }
                }
            }
        }

        // Also redact raw values from the feedback caller's context for sensitive keys,
        // preserving settings-level secrets already configured on self.redactor.
        let feedback_redactor = self.redactor.with_additional_secrets(secret_values);

        let mut redacted_fields = Vec::new();
        let safe_comment = redact_pii_string(comment_trimmed, &feedback_redactor);
        if safe_comment != comment_trimmed {
            redacted_fields.push("comment".to_owned());
        }
        let safe_context =
            redact_feedback_value(&raw_context, &feedback_redactor, &mut redacted_fields, "");
        let safe_labels: Vec<String> = clean_labels
            .into_iter()
            .map(|l| redact_pii_string(&l, &feedback_redactor))
            .collect();

        // Store untrusted_client_labels flag and redacted_fields inside context_json.
        let stored_context = json!({
            "labels": safe_labels,
            "untrusted_client_labels": true,
            "redacted_fields": redacted_fields,
            "details": safe_context,
        });

        let id = new_id();
        let now = now_utc();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO feedback_submissions (
                        id, user_uuid_id, run_id, flow_id, category, rating, comment, context_json, created_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&user_uuid_id)
                .bind(&req.run_id)
                .bind(&effective_flow_id)
                .bind(&category)
                .bind(req.rating)
                .bind(&safe_comment)
                .bind(stored_context.to_string())
                .bind(&now_s)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO feedback_submissions (
                        id, user_uuid_id, run_id, flow_id, category, rating, comment, context_json, created_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                )
                .bind(&id)
                .bind(&user_uuid_id)
                .bind(&req.run_id)
                .bind(&effective_flow_id)
                .bind(&category)
                .bind(req.rating.map(|v| v as i32))
                .bind(&safe_comment)
                .bind(&stored_context)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        Ok(FeedbackSubmission {
            id,
            user_uuid_id,
            run_id: req.run_id,
            flow_id: effective_flow_id,
            category,
            rating: req.rating,
            comment: safe_comment,
            labels: safe_labels,
            untrusted_client_labels: true,
            context: safe_context,
            redacted_fields,
            created_at: now_s,
        })
    }

    pub async fn list_feedback(&self) -> Result<Vec<FeedbackSubmission>, QueueError> {
        let mut items = Vec::new();
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT * FROM feedback_submissions ORDER BY created_at DESC LIMIT 200",
                )
                .fetch_all(pool)
                .await?;
                for row in rows {
                    let ctx_raw: String = row.try_get("context_json")?;
                    let stored = parse_json_or_default(&ctx_raw, json!({}));
                    items.push(feedback_from_stored(
                        row.try_get("id")?,
                        row.try_get("user_uuid_id")?,
                        row.try_get("run_id")?,
                        row.try_get("flow_id")?,
                        row.try_get("category")?,
                        row.try_get("rating")?,
                        row.try_get("comment")?,
                        stored,
                        row.try_get("created_at")?,
                    ));
                }
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    "SELECT * FROM feedback_submissions ORDER BY created_at DESC LIMIT 200",
                )
                .fetch_all(pool)
                .await?;
                for row in rows {
                    let stored: Value = row.try_get("context_json")?;
                    let created_at: DateTime<Utc> = row.try_get("created_at")?;
                    items.push(feedback_from_stored(
                        row.try_get("id")?,
                        row.try_get("user_uuid_id")?,
                        row.try_get("run_id")?,
                        row.try_get("flow_id")?,
                        row.try_get("category")?,
                        row.try_get::<Option<i32>, _>("rating")?.map(i64::from),
                        row.try_get("comment")?,
                        stored,
                        fmt_ts(created_at),
                    ));
                }
            }
        }
        Ok(items)
    }
}

#[allow(clippy::too_many_arguments)]
fn feedback_from_stored(
    id: String,
    user_uuid_id: Option<String>,
    run_id: Option<String>,
    flow_id: Option<String>,
    category: String,
    rating: Option<i64>,
    comment: String,
    stored: Value,
    created_at: String,
) -> FeedbackSubmission {
    let labels = stored
        .get("labels")
        .map(parse_string_vec_val)
        .unwrap_or_default();
    let untrusted_client_labels = stored
        .get("untrusted_client_labels")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let redacted_fields = stored
        .get("redacted_fields")
        .map(parse_string_vec_val)
        .unwrap_or_default();
    let context = stored.get("details").cloned().unwrap_or_else(|| json!({}));

    FeedbackSubmission {
        id,
        user_uuid_id,
        run_id,
        flow_id,
        category,
        rating,
        comment,
        labels,
        untrusted_client_labels,
        context,
        redacted_fields,
        created_at,
    }
}

struct ObservedDeviceSnapshot {
    sign_in_detected: bool,
    observed_screen: Value,
}

pub(crate) fn extract_xml_package_name(xml: &str) -> Option<String> {
    let marker = "package=\"";
    let start = xml.find(marker)? + marker.len();
    let rest = &xml[start..];
    let end = rest.find('"')?;
    let pkg = rest[..end].trim();
    if pkg.is_empty() {
        None
    } else {
        Some(pkg.to_owned())
    }
}

pub(crate) fn hierarchy_looks_like_sign_in(xml: &str, ui_text: &str) -> bool {
    let combined = format!(
        "{} {}",
        xml.to_ascii_lowercase(),
        ui_text.to_ascii_lowercase()
    );
    const SIGN_IN_MARKERS: [&str; 12] = [
        "sign in",
        "log in",
        "login",
        "two-factor",
        "2fa",
        "one-time password",
        "otp",
        "verification code",
        "verify your identity",
        "captcha",
        "recaptcha",
        "hcaptcha",
    ];
    SIGN_IN_MARKERS.iter().any(|m| combined.contains(m))
}

fn restore_step_to_adb_action(step: &RestoreStep, fallback_pkg: Option<&str>) -> Option<AdbAction> {
    let sel = &step.selector;
    let coord = |k: &str| {
        sel.get(k)
            .and_then(|v| v.as_i64())
            .and_then(|n| i32::try_from(n).ok())
    };
    let str_val = |k: &str| {
        sel.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    match step.action_type.trim().to_ascii_lowercase().as_str() {
        "tap" => Some(AdbAction::Tap {
            x: coord("x").unwrap_or(0),
            y: coord("y").unwrap_or(0),
        }),
        "back" => Some(AdbAction::Back),
        "home" => Some(AdbAction::Home),
        "recents" => Some(AdbAction::Recents),
        "swipe" => Some(AdbAction::Swipe {
            x1: coord("x1").unwrap_or(0),
            y1: coord("y1").unwrap_or(0),
            x2: coord("x2").unwrap_or(0),
            y2: coord("y2").unwrap_or(0),
            duration_ms: None,
        }),
        "launch_app" => Some(AdbAction::LaunchApp {
            package_name: str_val("package_name")
                .or_else(|| fallback_pkg.map(ToOwned::to_owned))
                .unwrap_or_else(|| "android.system".to_owned()),
            activity: str_val("activity"),
        }),
        _ => None,
    }
}
