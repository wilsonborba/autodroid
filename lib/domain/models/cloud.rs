use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_CLOUD_BASE_URL: &str = "https://api.asodya.com/apps/autodroid/v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnrollEngineRequest {
    pub engine_id: Option<String>,
    pub name: String,
    pub hostname: Option<String>,
    pub engine_version: Option<String>,
    pub capabilities: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudEngineView {
    pub id: String,
    pub user_uuid_id: String,
    pub name: String,
    pub hostname: Option<String>,
    pub engine_version: Option<String>,
    pub status: String,
    pub capabilities: Value,
    pub allocation_policy: Value,
    pub queue_paused: bool,
    pub last_heartbeat_at: Option<String>,
    pub enrolled_at: String,
    pub disconnected_by: Option<String>,
    pub disconnected_at: Option<String>,
    pub last_error_code: Option<String>,
    pub last_error_text: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnrollEngineResponse {
    pub engine: CloudEngineView,
    pub engine_token: String,
    pub token_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteEngineResponse {
    pub engine_id: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudDeviceReport {
    pub device_id: String,
    pub serial: String,
    pub display_name: String,
    pub state: String,
    pub is_active: bool,
    #[serde(default)]
    pub transport_summary: Value,
    pub last_seen_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudDeviceGroupReport {
    pub group_id: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub member_device_ids: Vec<String>,
    #[serde(default = "default_true")]
    pub is_active: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CloudRunReport {
    pub run_id: String,
    pub flow_id: Option<String>,
    pub device_id: Option<String>,
    pub status: String,
    #[serde(default)]
    pub progress_percent: i32,
    #[serde(default)]
    pub summary: Value,
    #[serde(default)]
    pub progress: Option<Value>,
    #[serde(default)]
    pub steps: Option<Vec<Value>>,
    #[serde(default)]
    pub events: Option<Vec<Value>>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudDecisionReport {
    pub decision_id: String,
    pub run_id: String,
    pub decision_type: String,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<Value>,
    pub status: String,
    pub selected_option: Option<String>,
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudStatsReport {
    pub cpu_percent: f64,
    pub memory_used_mb: i64,
    pub memory_total_mb: i64,
    pub active_devices: i32,
    pub online_devices: i32,
    pub queued_runs: i32,
    pub running_runs: i32,
    #[serde(default)]
    pub metrics: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CloudEngineCatalog {
    #[serde(default)]
    pub emulators: Value,
    #[serde(default)]
    pub host_capacity: Value,
    #[serde(default)]
    pub queue_settings: Value,
    #[serde(default)]
    pub flows: Vec<Value>,
    #[serde(default)]
    pub steps: Vec<Value>,
    #[serde(default)]
    pub screens: Vec<Value>,
    #[serde(default)]
    pub transitions: Vec<Value>,
    #[serde(default)]
    pub observations: Vec<Value>,
    #[serde(default)]
    pub input_sets: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CloudHeartbeatRequest {
    pub hostname: Option<String>,
    pub engine_version: Option<String>,
    pub capabilities: Option<Value>,
    pub queue_paused: Option<bool>,
    pub allocation_policy: Option<Value>,
    pub devices: Option<Vec<CloudDeviceReport>>,
    pub device_groups: Option<Vec<CloudDeviceGroupReport>>,
    pub runs: Option<Vec<CloudRunReport>>,
    pub decisions: Option<Vec<CloudDecisionReport>>,
    pub stats: Option<CloudStatsReport>,
    pub catalog: Option<CloudEngineCatalog>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudCommandView {
    pub id: String,
    pub engine_id: String,
    pub user_uuid_id: String,
    pub command_type: String,
    pub payload: Value,
    pub status: String,
    pub result: Option<Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub dispatched_at: Option<String>,
    pub completed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HeartbeatResponseData {
    pub engine_id: String,
    pub status: String,
    pub server_time: String,
    pub commands: Vec<CloudCommandView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandResultRequest {
    pub status: String,
    pub result: Option<Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EngineDisconnectRequest {
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudEngineStatsView {
    pub engine_id: String,
    pub user_uuid_id: String,
    pub engine_status: String,
    pub queue_paused: bool,
    pub cpu_percent: f64,
    pub memory_used_mb: i64,
    pub memory_total_mb: i64,
    pub active_devices: i32,
    pub online_devices: i32,
    pub total_devices: i64,
    pub queued_runs: i32,
    pub running_runs: i32,
    pub pending_decisions: i64,
    pub metrics: Value,
    pub captured_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudEngineDeviceView {
    pub id: String,
    pub engine_id: String,
    pub user_uuid_id: String,
    pub device_id: String,
    pub serial: String,
    pub display_name: String,
    pub state: String,
    pub is_active: bool,
    pub transport_summary: Value,
    pub last_seen_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudEngineGroupView {
    pub id: String,
    pub engine_id: String,
    pub user_uuid_id: String,
    pub group_id: String,
    pub name: String,
    pub description: Option<String>,
    pub member_device_ids: Vec<String>,
    pub is_active: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CreateDeviceGroupRequest {
    pub group_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub member_device_ids: Option<Vec<String>>,
    pub is_active: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UpdateDeviceGroupRequest {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub description: Option<Option<String>>,
    pub is_active: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AllocationPolicyUpdateResponse {
    pub engine_id: String,
    pub allocation_policy: Value,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceGroupMutationResponse {
    pub group: CloudEngineGroupView,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceGroupDeleteResponse {
    pub engine_id: String,
    pub group_id: String,
    pub deleted: bool,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CreateRunRequest {
    pub run_id: Option<String>,
    pub flow_id: Option<String>,
    pub input_set_id: Option<String>,
    pub device_id: Option<String>,
    pub device_group_id: Option<String>,
    #[serde(default)]
    pub target_device_ids: Vec<String>,
    #[serde(default)]
    pub target_group_ids: Vec<String>,
    pub allocation_mode: Option<Value>,
    pub priority: Option<i64>,
    pub input_payload: Option<Value>,
    pub auto_continue_after_disconnect: Option<bool>,
    pub account_check: Option<Value>,
    pub decision_wait_seconds: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloudPauseRunRequest {
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CloudResumeRunRequest {
    pub observed_screen: Option<Value>,
    pub observed_account_id: Option<String>,
    pub observed_handle: Option<String>,
    pub acknowledge_unknown_outcome: Option<bool>,
    pub target_gone: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudEngineRunView {
    pub id: String,
    pub engine_id: String,
    pub user_uuid_id: String,
    pub run_id: String,
    pub flow_id: Option<String>,
    pub device_id: Option<String>,
    pub status: String,
    pub progress_percent: i32,
    pub summary: Value,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunCreatedResponse {
    pub run: CloudEngineRunView,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunControlResponse {
    pub engine_id: String,
    pub run_id: String,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QueueControlResponse {
    pub engine_id: String,
    pub queue_paused: bool,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudEngineDecisionView {
    pub id: String,
    pub engine_id: String,
    pub user_uuid_id: String,
    pub decision_id: String,
    pub run_id: String,
    pub decision_type: String,
    pub prompt: String,
    pub options: Vec<Value>,
    pub status: String,
    pub selected_option: Option<String>,
    pub resolved_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnswerDecisionRequest {
    pub selected_option: String,
    pub resolution_payload: Option<Value>,
    pub answer_note: Option<String>,
    pub observed_screen: Option<Value>,
    pub target_gone: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudCommandAcceptedResponse {
    pub engine_id: String,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecisionAnsweredResponse {
    pub decision: CloudEngineDecisionView,
    pub command: CloudCommandView,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DecisionsListQuery {
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LocalCloudEnrollRequest {
    pub cloud_base_url: Option<String>,
    pub user_uuid_id: Option<String>,
    pub engine_id: Option<String>,
    pub engine_name: Option<String>,
    pub hostname: Option<String>,
    pub engine_version: Option<String>,
    pub capabilities: Option<Value>,
    pub engine_token: Option<String>,
    pub session_cookie: Option<String>,
    pub csrf_token: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalCloudDisconnectRequest {
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalCloudStatusView {
    pub mode: String,
    pub is_enrolled: bool,
    pub is_connected: bool,
    pub engine_id: Option<String>,
    pub engine_name: Option<String>,
    pub user_uuid_id: Option<String>,
    pub cloud_base_url: String,
    pub enrollment_status: String,
    pub communication_status: String,
    pub disconnected_by: Option<String>,
    pub disconnected_at: Option<String>,
    pub last_heartbeat_at: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_error_code: Option<String>,
    pub last_error_text: Option<String>,
}

/// Internal credential handle used only by the local engine sync task and cloud client.
/// Does not implement Serialize so credentials cannot be emitted in API payloads.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalCloudCredentials {
    pub engine_id: String,
    pub engine_name: Option<String>,
    pub user_uuid_id: Option<String>,
    pub cloud_base_url: String,
    pub engine_token: String,
}

impl fmt::Debug for LocalCloudCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalCloudCredentials")
            .field("engine_id", &self.engine_id)
            .field("engine_name", &self.engine_name)
            .field("user_uuid_id", &self.user_uuid_id)
            .field("cloud_base_url", &self.cloud_base_url)
            .field("engine_token", &"[redacted]")
            .finish()
    }
}

fn default_true() -> bool {
    true
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}
