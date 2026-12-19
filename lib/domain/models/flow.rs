use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

fn default_json_object() -> Value {
    json!({})
}

fn default_true() -> bool {
    true
}

fn default_input_type() -> String {
    "string".to_owned()
}

fn default_timeout_ms() -> i32 {
    10_000
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcomeKind {
    CommandSent,
    ConfirmedArrival,
    WrongScreen,
    Unknown,
}

impl ActionOutcomeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CommandSent => "command_sent",
            Self::ConfirmedArrival => "confirmed_arrival",
            Self::WrongScreen => "wrong_screen",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for ActionOutcomeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ActionOutcomeKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "command_sent" => Ok(Self::CommandSent),
            "confirmed_arrival" => Ok(Self::ConfirmedArrival),
            "wrong_screen" => Ok(Self::WrongScreen),
            "unknown" => Ok(Self::Unknown),
            other => Err(format!("invalid action outcome kind: '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ScreenElement {
    #[serde(default)]
    pub resource_id: Option<String>,
    #[serde(default)]
    pub class_name: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub content_desc: Option<String>,
    #[serde(default)]
    pub clickable: bool,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub scrollable: bool,
    #[serde(default)]
    pub is_dynamic_content: bool,
    #[serde(default)]
    pub container_role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScreenSnapshot {
    #[serde(alias = "app_package")]
    pub package_name: String,
    #[serde(default)]
    pub activity_name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub hierarchy_xml: Option<String>,
    #[serde(default)]
    pub elements: Vec<ScreenElement>,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub android_version: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordedScreen {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub package_name: String,
    pub activity_name: Option<String>,
    pub fingerprint: String,
    pub structural_signature: String,
    pub title: Option<String>,
    pub hierarchy_xml: Option<String>,
    pub elements: Vec<ScreenElement>,
    pub metadata: Value,
    pub app_version: Option<String>,
    pub android_version: Option<String>,
    pub device_id: Option<String>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScreenMatch {
    pub screen: RecordedScreen,
    pub similarity: f64,
    pub exact_fingerprint: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordedTransition {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub package_name: String,
    pub from_screen_id: String,
    pub to_screen_id: String,
    pub action_type: String,
    pub selector: Value,
    pub is_dangerous: bool,
    pub repeatable: bool,
    pub is_relaunch: bool,
    pub success_count: i64,
    pub failure_count: i64,
    pub unknown_count: i64,
    pub wrong_screen_count: i64,
    pub avg_duration_ms: i64,
    pub ewma_duration_ms: f64,
    pub recovery_ms_avg: f64,
    pub last_app_version: Option<String>,
    pub last_android_version: Option<String>,
    pub last_device_id: Option<String>,
    pub last_outcome_kind: Option<ActionOutcomeKind>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScreenObservation {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub user_uuid_id: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(alias = "app_package")]
    pub package_name: String,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub android_version: Option<String>,
    #[serde(default)]
    pub from_screen: Option<ScreenSnapshot>,
    #[serde(default)]
    pub from_screen_id: Option<String>,
    #[serde(default)]
    pub to_screen: Option<ScreenSnapshot>,
    #[serde(default)]
    pub to_screen_id: Option<String>,
    #[serde(default)]
    pub expected_screen_id: Option<String>,
    #[serde(default)]
    pub transition_id: Option<String>,
    pub action_type: String,
    #[serde(default = "default_json_object")]
    pub selector: Value,
    #[serde(default = "default_json_object")]
    pub action_payload: Value,
    pub outcome_kind: ActionOutcomeKind,
    pub duration_ms: i64,
    #[serde(default)]
    pub recovery_ms: i64,
    #[serde(default = "default_true")]
    pub repeatable: bool,
    #[serde(default)]
    pub is_dangerous: bool,
    #[serde(default)]
    pub is_relaunch: bool,
    #[serde(default = "default_json_object")]
    pub context: Value,
    #[serde(default)]
    pub observed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActionObservation {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub run_id: Option<String>,
    pub device_id: Option<String>,
    pub package_name: String,
    pub app_version: Option<String>,
    pub android_version: Option<String>,
    pub from_screen_id: Option<String>,
    pub to_screen_id: Option<String>,
    pub expected_screen_id: Option<String>,
    pub transition_id: Option<String>,
    pub from_fingerprint: Option<String>,
    pub to_fingerprint: Option<String>,
    pub action_type: String,
    pub selector: Value,
    pub action_payload: Value,
    pub outcome_kind: ActionOutcomeKind,
    pub duration_ms: i64,
    pub recovery_ms: i64,
    pub repeatable: bool,
    pub is_dangerous: bool,
    pub context: Value,
    pub observed_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordObservationResult {
    pub observation: ActionObservation,
    pub from_screen: Option<RecordedScreen>,
    pub to_screen: Option<RecordedScreen>,
    pub transition: Option<RecordedTransition>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoutePlanRequest {
    #[serde(alias = "app_package")]
    pub package_name: String,
    #[serde(alias = "from_screen_id")]
    pub current_screen_id: String,
    #[serde(alias = "to_screen_id")]
    pub destination_screen_id: String,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub android_version: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub allow_dangerous_actions: bool,
    #[serde(default = "default_true")]
    pub allow_relaunch: bool,
    #[serde(default)]
    pub app_entry_screen_id: Option<String>,
    #[serde(default)]
    pub relaunch_startup_ms: Option<f64>,
    #[serde(default)]
    pub max_alternatives: Option<usize>,
    #[serde(default)]
    pub candidate_limit: Option<usize>,
    #[serde(default)]
    pub now: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlannedStep {
    pub transition_id: String,
    pub from_screen_id: String,
    pub to_screen_id: String,
    pub action_type: String,
    pub selector: Value,
    pub is_relaunch: bool,
    pub repeatable: bool,
    pub is_dangerous: bool,
    pub auto_retry_allowed: bool,
    pub estimated_cost_ms: f64,
    pub expected_attempt_ms: f64,
    pub recovery_ms: f64,
    pub success_probability: f64,
    pub failure_probability: f64,
    pub effective_samples: f64,
    pub version_matched: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteAlternative {
    pub steps: Vec<PlannedStep>,
    pub estimated_cost_ms: f64,
    pub total_steps: usize,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoutePlanResult {
    pub planner_version: String,
    pub scorer_version: String,
    pub package_name: String,
    pub current_screen_id: String,
    pub destination_screen_id: String,
    pub selected_steps: Vec<PlannedStep>,
    pub estimated_cost_ms: f64,
    pub reason: String,
    pub alternatives: Vec<RouteAlternative>,
    pub evaluated_candidates: usize,
    pub truncated_candidates: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkTaskSpec {
    pub name: String,
    pub request: RoutePlanRequest,
    pub transitions: Vec<RecordedTransition>,
    #[serde(default)]
    pub observations: Vec<ActionObservation>,
    pub trials: usize,
    #[serde(default)]
    pub device_profile: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkPlannerMetrics {
    pub planner_version: String,
    pub scorer_version: String,
    pub total_trials: usize,
    pub confirmed_arrivals: usize,
    pub confirmed_arrival_rate: f64,
    pub median_time_ms: f64,
    pub p95_time_ms: f64,
    pub mean_action_count: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileBenchmarkSummary {
    pub fewest_steps: BenchmarkPlannerMetrics,
    pub python_v1: BenchmarkPlannerMetrics,
    pub weighted_dijkstra: BenchmarkPlannerMetrics,
    pub weighted_wins_on_confirmed_arrival_rate: bool,
    pub weighted_wins_on_median_ms: bool,
    pub weighted_wins_on_p95_ms: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkComparisonResult {
    pub seed: u64,
    pub fewest_steps: BenchmarkPlannerMetrics,
    pub python_v1: BenchmarkPlannerMetrics,
    pub weighted_dijkstra: BenchmarkPlannerMetrics,
    pub weighted_wins_on_confirmed_arrival_rate: bool,
    pub weighted_wins_on_median_ms: bool,
    pub weighted_wins_on_p95_ms: bool,
    #[serde(default)]
    pub by_device_profile: BTreeMap<String, ProfileBenchmarkSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FlowInputSpec {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub flow_id: Option<String>,
    pub input_key: String,
    #[serde(default = "default_input_type")]
    pub input_type: String,
    #[serde(default = "default_true")]
    pub is_required: bool,
    #[serde(default)]
    pub is_secret: bool,
    #[serde(default)]
    pub default_value: Option<Value>,
    #[serde(default)]
    pub branch_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SharedStep {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub package_name: Option<String>,
    pub action_type: String,
    pub selector: Value,
    pub params: Value,
    pub is_dangerous: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FlowStep {
    pub id: String,
    pub flow_id: String,
    pub step_order: i32,
    pub name: String,
    pub shared_step_id: Option<String>,
    pub child_flow_id: Option<String>,
    pub action_type: String,
    pub selector: Value,
    pub params: Value,
    pub expected_screen_id: Option<String>,
    pub timeout_ms: i32,
    pub max_retries: i32,
    pub is_dangerous: bool,
    pub repeatable: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedFlow {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub package_name: String,
    pub version: i32,
    pub is_active: bool,
    pub allow_dangerous_actions: bool,
    pub config: Value,
    pub steps: Vec<FlowStep>,
    pub inputs: Vec<FlowInputSpec>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CreateSharedStepRequest {
    #[serde(default)]
    pub user_uuid_id: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, alias = "app_package")]
    pub package_name: Option<String>,
    pub action_type: String,
    #[serde(default = "default_json_object")]
    pub selector: Value,
    #[serde(default = "default_json_object")]
    pub params: Value,
    #[serde(default)]
    pub is_dangerous: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct UpdateSharedStepRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(alias = "app_package")]
    pub package_name: Option<String>,
    pub action_type: Option<String>,
    pub selector: Option<Value>,
    pub params: Option<Value>,
    pub is_dangerous: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CreateFlowStepRequest {
    #[serde(default)]
    pub step_order: Option<i32>,
    pub name: String,
    #[serde(default)]
    pub shared_step_id: Option<String>,
    #[serde(default)]
    pub child_flow_id: Option<String>,
    pub action_type: String,
    #[serde(default = "default_json_object")]
    pub selector: Value,
    #[serde(default = "default_json_object")]
    pub params: Value,
    #[serde(default)]
    pub expected_screen_id: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: i32,
    #[serde(default)]
    pub max_retries: i32,
    #[serde(default)]
    pub is_dangerous: bool,
    #[serde(default = "default_true")]
    pub repeatable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CreateFlowRequest {
    #[serde(default)]
    pub user_uuid_id: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(alias = "app_package")]
    pub package_name: String,
    #[serde(default)]
    pub allow_dangerous_actions: bool,
    #[serde(default = "default_json_object")]
    pub config: Value,
    #[serde(default)]
    pub steps: Vec<CreateFlowStepRequest>,
    #[serde(default)]
    pub inputs: Vec<FlowInputSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct UpdateFlowRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(alias = "app_package")]
    pub package_name: Option<String>,
    pub is_active: Option<bool>,
    pub allow_dangerous_actions: Option<bool>,
    pub config: Option<Value>,
    pub steps: Option<Vec<CreateFlowStepRequest>>,
    pub inputs: Option<Vec<FlowInputSpec>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ComposeFlowItem {
    pub flow_id: String,
    #[serde(default = "default_json_object")]
    pub inputs: Value,
    #[serde(default)]
    pub active_branches: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ComposeRunRequest {
    pub device_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub user_uuid_id: Option<String>,
    pub flows: Vec<ComposeFlowItem>,
    #[serde(default = "default_json_object")]
    pub shared_inputs: Value,
    #[serde(default = "default_true")]
    pub stop_on_failure: bool,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub android_version: Option<String>,
    #[serde(default)]
    pub step_simulations: Vec<SimulatedStepOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ComposeChildPlan {
    pub order: usize,
    pub flow_id: String,
    pub flow_name: String,
    pub package_name: String,
    pub requires_app_switch: bool,
    pub step_count: usize,
    pub validated_inputs: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ComposeRunPlan {
    pub run_id: String,
    pub device_id: String,
    pub child_flows: Vec<ComposeChildPlan>,
    pub total_steps: usize,
    pub app_switches: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SimulatedStepOutcome {
    #[serde(default)]
    pub action_type: Option<String>,
    #[serde(default)]
    pub package_name: Option<String>,
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(default)]
    pub command_failed: bool,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub observed_screen: Option<ScreenSnapshot>,
    #[serde(default)]
    pub observed_screen_id: Option<String>,
    #[serde(default)]
    pub recovery_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SingleActionRequest {
    #[serde(default)]
    pub user_uuid_id: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(alias = "app_package")]
    pub package_name: String,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub android_version: Option<String>,
    #[serde(default)]
    pub from_screen: Option<ScreenSnapshot>,
    #[serde(default)]
    pub from_screen_id: Option<String>,
    #[serde(default)]
    pub expected_screen_id: Option<String>,
    #[serde(default)]
    pub expected_screen: Option<ScreenSnapshot>,
    pub action_type: String,
    #[serde(default = "default_json_object")]
    pub selector: Value,
    #[serde(default = "default_json_object")]
    pub params: Value,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: i32,
    #[serde(default = "default_true")]
    pub repeatable: bool,
    #[serde(default)]
    pub is_dangerous: bool,
    #[serde(default)]
    pub observed_screen: Option<ScreenSnapshot>,
    #[serde(default)]
    pub observed_screen_id: Option<String>,
    #[serde(default)]
    pub recovery_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecuteFlowRequest {
    pub device_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub user_uuid_id: Option<String>,
    #[serde(default = "default_json_object")]
    pub inputs: Value,
    #[serde(default)]
    pub active_branches: Option<Vec<String>>,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub android_version: Option<String>,
    #[serde(default)]
    pub step_simulations: Vec<SimulatedStepOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NavigateRouteRequest {
    pub device_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub user_uuid_id: Option<String>,
    #[serde(flatten)]
    pub plan_request: RoutePlanRequest,
    #[serde(default)]
    pub timeout_ms_per_step: Option<i32>,
    #[serde(default)]
    pub step_simulations: Vec<SimulatedStepOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutedStepOutcome {
    pub step_order: i32,
    pub child_flow_id: Option<String>,
    pub package_name: String,
    pub step_name: String,
    pub action_type: String,
    pub status: String,
    pub outcome_kind: ActionOutcomeKind,
    pub screen_id: Option<String>,
    pub duration_ms: i64,
    pub wait_elapsed_ms: i64,
    pub observation_id: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SingleRequestExecutionResult {
    pub run_id: String,
    pub device_id: String,
    pub status: String,
    pub planner_version: Option<String>,
    pub scorer_version: Option<String>,
    pub current_app_package: Option<String>,
    pub current_child_flow_id: Option<String>,
    pub current_step_order: Option<i32>,
    pub completed_steps: Vec<ExecutedStepOutcome>,
    pub failed_step: Option<ExecutedStepOutcome>,
    pub total_duration_ms: i64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WaitScreenOutcome {
    Matched {
        snapshot: ScreenSnapshot,
        similarity: f64,
        elapsed_ms: i64,
        polls: usize,
    },
    WrongScreen {
        snapshot: ScreenSnapshot,
        elapsed_ms: i64,
        polls: usize,
    },
    Timeout {
        last_snapshot: Option<ScreenSnapshot>,
        elapsed_ms: i64,
        polls: usize,
    },
}
