use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_DECISION_WAIT_SECONDS: i64 = 900;
pub const MAX_DECISION_WAIT_SECONDS: i64 = 604_800;
pub const DEFAULT_RUN_PRIORITY: i64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Paused,
    WaitingForSignIn,
    WaitingForDecision,
    PausedUnknownOutcome,
    Disconnected,
    Completed,
    Failed,
    Cancelled,
    Stopped,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::WaitingForSignIn => "waiting_for_sign_in",
            Self::WaitingForDecision => "waiting_for_decision",
            Self::PausedUnknownOutcome => "paused_unknown_outcome",
            Self::Disconnected => "disconnected",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Stopped => "stopped",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Stopped
        )
    }

    pub fn is_waiting_for_human(&self) -> bool {
        matches!(
            self,
            Self::WaitingForSignIn | Self::WaitingForDecision | Self::PausedUnknownOutcome
        )
    }

    pub fn can_resume(&self) -> bool {
        matches!(
            self,
            Self::Paused
                | Self::WaitingForSignIn
                | Self::WaitingForDecision
                | Self::PausedUnknownOutcome
                | Self::Disconnected
        )
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RunStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "waiting_for_sign_in" => Ok(Self::WaitingForSignIn),
            "waiting_for_decision" => Ok(Self::WaitingForDecision),
            "paused_unknown_outcome" => Ok(Self::PausedUnknownOutcome),
            "disconnected" => Ok(Self::Disconnected),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "stopped" => Ok(Self::Stopped),
            other => Err(format!("unknown run status: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepOutcomeKind {
    Success,
    Failed,
    Unknown,
    Skipped,
    Paused,
    Disconnected,
    SignInRequired,
    DecisionRequired,
}

impl StepOutcomeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Skipped => "skipped",
            Self::Paused => "paused",
            Self::Disconnected => "disconnected",
            Self::SignInRequired => "sign_in_required",
            Self::DecisionRequired => "decision_required",
        }
    }
}

impl fmt::Display for StepOutcomeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StepOutcomeKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "success" => Ok(Self::Success),
            "failed" => Ok(Self::Failed),
            "unknown" => Ok(Self::Unknown),
            "skipped" => Ok(Self::Skipped),
            "paused" => Ok(Self::Paused),
            "disconnected" => Ok(Self::Disconnected),
            "sign_in_required" => Ok(Self::SignInRequired),
            "decision_required" => Ok(Self::DecisionRequired),
            other => Err(format!("unknown step outcome kind: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationMode {
    #[default]
    #[serde(rename = "automatic", alias = "auto")]
    Auto,
    Manual,
}

impl AllocationMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "automatic",
            Self::Manual => "manual",
        }
    }
}

impl FromStr for AllocationMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "automatic" | "auto" => Ok(Self::Auto),
            "manual" => Ok(Self::Manual),
            other => Err(format!("unknown allocation mode: {other}")),
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCheckSpec {
    #[serde(default)]
    pub expected_account_id: Option<String>,
    #[serde(default)]
    pub expected_handle: Option<String>,
    #[serde(default)]
    pub expected_email_hash: Option<String>,
    #[serde(default)]
    pub expected_screen_id: Option<String>,
    #[serde(default = "default_true")]
    pub required: bool,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_external: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub flow_id: Option<String>,
    pub input_set_id: Option<String>,
    pub device_id: Option<String>,
    pub device_group_id: Option<String>,
    pub target_device_ids: Vec<String>,
    pub target_group_ids: Vec<String>,
    pub allocation_mode: AllocationMode,
    pub status: RunStatus,
    pub priority: i64,
    pub trigger_source: String,
    pub input_payload: Value,
    pub result: Option<Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub auto_continue_after_disconnect: bool,
    pub account_check: Option<AccountCheckSpec>,
    pub pause_reason: Option<String>,
    pub pause_requested: bool,
    pub reserved_device_id: Option<String>,
    pub reservation_expires_at: Option<String>,
    pub current_app: Option<String>,
    pub current_child_flow_id: Option<String>,
    pub current_step_order: Option<i64>,
    pub planner_version: Option<String>,
    pub scorer_version: Option<String>,
    pub claimed_by_worker: Option<String>,
    pub claimed_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub last_observed_screen: Option<Value>,
    pub decision_wait_seconds: Option<i64>,
    pub scheduled_for: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunDetail {
    #[serde(flatten)]
    pub run: Run,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_notice: Option<PauseNotice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunStep {
    #[serde(flatten, default)]
    pub telemetry: BTreeMap<String, Value>,
    pub id: String,
    pub run_id: String,
    pub flow_step_id: Option<String>,
    pub step_order: i64,
    pub step_name: String,
    pub status: String,
    pub attempt: i64,
    pub screen_id: Option<String>,
    pub intent: Option<Value>,
    pub output: Option<Value>,
    pub outcome_kind: Option<String>,
    pub repeatable: bool,
    pub duration_ms: Option<i64>,
    pub device_id: Option<String>,
    pub observed_screen: Option<Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunEvent {
    pub id: String,
    pub run_id: String,
    pub run_step_id: Option<String>,
    pub event_type: String,
    pub severity: String,
    pub message: String,
    pub payload: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecisionOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub action_hint: Option<Value>,
    #[serde(default)]
    pub is_dangerous: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PauseNotice {
    pub run_id: String,
    pub status: RunStatus,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Vec<DecisionOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserved_device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservation_expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_screen: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDecision {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub run_id: String,
    pub run_step_id: Option<String>,
    pub decision_type: String,
    #[serde(alias = "prompt")]
    pub question: String,
    pub options: Vec<DecisionOption>,
    pub status: String,
    pub selected_option: Option<String>,
    pub resolution_payload: Option<Value>,
    pub resolved_by_user_uuid_id: Option<String>,
    pub answer_note: Option<String>,
    pub target_context: Option<Value>,
    pub wait_seconds: Option<i64>,
    pub expires_at: Option<String>,
    pub resolved_at: Option<String>,
    pub applied_at: Option<String>,
    pub pause_notice: Option<PauseNotice>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunProgress {
    pub run_id: String,
    pub status: RunStatus,
    pub device_id: Option<String>,
    pub reserved_device_id: Option<String>,
    pub reservation_expires_at: Option<String>,
    pub pause_reason: Option<String>,
    pub pause_requested: bool,
    pub current_app: Option<String>,
    pub current_child_flow_id: Option<String>,
    pub current_step_order: Option<i64>,
    pub total_steps: i64,
    pub completed_steps: i64,
    pub failed_steps: i64,
    pub unknown_outcome_steps: i64,
    pub progress_percent: i64,
    pub pending_decision_count: i64,
    pub last_observed_screen: Option<Value>,
    pub last_event: Option<RunEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_pause_notice: Option<PauseNotice>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputSet {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub flow_id: String,
    pub name: String,
    pub values: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueControlState {
    pub is_stopped: bool,
    pub stopped_reason: Option<String>,
    pub stopped_at: Option<String>,
    pub stopped_by_user_uuid_id: Option<String>,
    pub default_decision_wait_seconds: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueStatusOverview {
    pub control: QueueControlState,
    pub counts: BTreeMap<String, i64>,
    pub total_runs: i64,
    pub pending_decisions: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackSubmission {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub run_id: Option<String>,
    pub flow_id: Option<String>,
    pub category: String,
    pub rating: Option<i64>,
    pub comment: String,
    pub labels: Vec<String>,
    pub untrusted_client_labels: bool,
    pub context: Value,
    pub redacted_fields: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeTargetStatus {
    Ready,
    NeedsRestore,
    UnreachableTarget,
    TargetGone,
    AccountMismatch,
    SignInStillRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreStep {
    pub source: String,
    pub action_type: String,
    pub selector: Value,
    pub from_screen_id: Option<String>,
    pub to_screen_id: Option<String>,
    pub repeatable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeContextPlan {
    pub status: ResumeTargetStatus,
    pub current_screen_id: Option<String>,
    pub target_screen_id: Option<String>,
    pub restore_steps: Vec<RestoreStep>,
    pub reason: Option<String>,
    pub verified_account: Option<bool>,
    pub reverified_screen: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubmitRunRequest {
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub flow_id: Option<String>,
    #[serde(default)]
    pub input_set_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub device_group_id: Option<String>,
    #[serde(default)]
    pub target_device_ids: Vec<String>,
    #[serde(default)]
    pub target_group_ids: Vec<String>,
    #[serde(default)]
    pub allocation_mode: Option<AllocationMode>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub trigger_source: Option<String>,
    #[serde(default)]
    pub input_payload: Option<Value>,
    #[serde(default)]
    pub auto_continue_after_disconnect: Option<bool>,
    #[serde(default)]
    pub account_check: Option<AccountCheckSpec>,
    #[serde(default)]
    pub decision_wait_seconds: Option<i64>,
    #[serde(default)]
    pub current_app: Option<String>,
    #[serde(default)]
    pub planner_version: Option<String>,
    #[serde(default)]
    pub scorer_version: Option<String>,
    #[serde(default)]
    pub scheduled_for: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListRunsQuery {
    pub status: Option<String>,
    pub device_id: Option<String>,
    pub flow_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListDecisionsQuery {
    pub status: Option<String>,
    pub run_id: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PauseRunRequest {
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub observed_screen: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResumeRunRequest {
    #[serde(default)]
    pub observed_screen: Option<Value>,
    #[serde(default)]
    pub observed_account_id: Option<String>,
    #[serde(default)]
    pub observed_handle: Option<String>,
    #[serde(default)]
    pub observed_email_hash: Option<String>,
    #[serde(default)]
    pub sign_in_detected: Option<bool>,
    #[serde(default)]
    pub acknowledge_unknown_outcome: Option<bool>,
    #[serde(default)]
    pub target_gone: Option<bool>,
    #[serde(default)]
    pub target_context: Option<Value>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReprioritizeRequest {
    pub priority: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CancelRunRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueStopRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateQueueSettingsRequest {
    pub default_decision_wait_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateDecisionRequest {
    pub decision_type: String,
    #[serde(alias = "prompt")]
    pub question: String,
    #[serde(default)]
    pub options: Vec<DecisionOption>,
    #[serde(default)]
    pub run_step_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub wait_seconds: Option<i64>,
    #[serde(default)]
    pub target_context: Option<Value>,
    #[serde(default)]
    pub observed_screen: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerDecisionRequest {
    pub selected_option: String,
    #[serde(default)]
    pub resolution_payload: Option<Value>,
    #[serde(default)]
    pub answer_note: Option<String>,
    #[serde(default)]
    pub observed_screen: Option<Value>,
    #[serde(default)]
    pub target_gone: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerDecisionResult {
    pub decision: PendingDecision,
    pub run: Run,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_context: Option<ResumeContextPlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeRunResult {
    pub run: Run,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_context: Option<ResumeContextPlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateInputSetRequest {
    pub flow_id: String,
    pub name: String,
    pub values: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateInputSetRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub values: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitFeedbackRequest {
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub flow_id: Option<String>,
    pub category: String,
    #[serde(default)]
    pub rating: Option<i64>,
    pub comment: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub context: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordStepIntentRequest {
    pub step_order: i64,
    pub step_name: String,
    #[serde(default)]
    pub flow_step_id: Option<String>,
    #[serde(default)]
    pub attempt: i64,
    pub intent: Value,
    #[serde(default)]
    pub repeatable: bool,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordStepOutcomeRequest {
    pub step_id: String,
    pub status: String,
    pub outcome_kind: StepOutcomeKind,
    #[serde(default)]
    pub screen_id: Option<String>,
    #[serde(default)]
    pub output: Option<Value>,
    #[serde(default)]
    pub observed_screen: Option<Value>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeleteRunQuery {
    #[serde(default)]
    pub force: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListInputSetsQuery {
    pub flow_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateExternalRun {
    pub trigger_source: Option<String>,
    pub flow_id: Option<String>,
    pub device_id: Option<String>,
    pub input_payload: Option<Value>,
    pub metadata: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct ExternalEvent {
    pub event_type: String,
    pub run_step_id: Option<String>,
    pub message: String,
    pub severity: Option<String>,
    pub payload: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CompleteExternalRun {
    pub status: Option<RunStatus>,
    pub result: Option<Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub struct ExternalStepIntent<'a> {
    pub device_id: &'a str,
    pub action_type: &'a str,
    pub step_name: Option<&'a str>,
    pub platform: &'a str,
    pub transport_type: &'a str,
    pub package_name: Option<&'a str>,
    pub snapshot_mode: &'a str,
    pub metadata: Option<&'a Value>,
    pub redact_input: bool,
}

#[derive(Debug, Default)]
pub struct ExternalStepOutcome {
    pub package_name: Option<String>,
    pub from_screen_id: Option<String>,
    pub to_screen_id: Option<String>,
    pub observation_id: Option<String>,
    pub duration_ms: i64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub outcome_kind: Option<String>,
    pub status: Option<String>,
    pub snapshot_mode: Option<String>,
    pub transport_type: Option<String>,
}
