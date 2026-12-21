use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dal::local::adb::{AdbAction, AdbActionOutput, AdbConnectResult, AdbPairResult};
use crate::dal::local::emulator::{AvdInfo, HostCapacity};
use crate::domain::models::flow::ScreenSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityStatus {
    Verified,
    WaitingIdentityConfirmation,
    ConfirmedSeparate,
}

impl IdentityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::WaitingIdentityConfirmation => "waiting_identity_confirmation",
            Self::ConfirmedSeparate => "confirmed_separate",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "waiting_identity_confirmation" => Self::WaitingIdentityConfirmation,
            "confirmed_separate" => Self::ConfirmedSeparate,
            _ => Self::Verified,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationMode {
    Manual,
    Automatic,
}

impl AllocationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Automatic => "automatic",
        }
    }

    pub fn from_db(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "manual" => Some(Self::Manual),
            "automatic" => Some(Self::Automatic),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTransport {
    pub id: String,
    pub device_id: String,
    pub transport_type: String,
    pub endpoint: String,
    pub priority: i64,
    pub state: String,
    pub is_preferred: bool,
    pub last_connected_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub serial: String,
    pub display_name: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub android_version: Option<String>,
    pub sdk_int: Option<i64>,
    pub hardware_serial: Option<String>,
    pub android_id: Option<String>,
    pub platform: String,
    pub is_emulator: bool,
    pub avd_name: Option<String>,
    pub state: String,
    pub is_active: bool,
    pub manual_selected: bool,
    pub automatic_allocation: bool,
    pub identity_status: IdentityStatus,
    pub pending_identity_of: Option<String>,
    pub capacity: i64,
    pub active_transport_id: Option<String>,
    pub capabilities: Value,
    pub transports: Vec<DeviceTransport>,
    pub group_ids: Vec<String>,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllocationPolicy {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub name: String,
    pub mode: AllocationMode,
    pub strategy: String,
    pub default_group_id: Option<String>,
    pub max_concurrent_runs_per_device: i64,
    pub require_healthy_transport: bool,
    pub max_parallel_emulators: i64,
    pub max_cpu_percent: f64,
    pub min_free_memory_mb: i64,
    pub idle_emulator_release_seconds: i64,
    pub selected_device_ids: Vec<String>,
    pub is_default: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateAllocationPolicyRequest {
    #[serde(default)]
    pub mode: Option<AllocationMode>,
    #[serde(default)]
    pub strategy: Option<String>,
    #[serde(default)]
    pub default_group_id: Option<String>,
    #[serde(default)]
    pub max_concurrent_runs_per_device: Option<i64>,
    #[serde(default)]
    pub require_healthy_transport: Option<bool>,
    #[serde(default)]
    pub max_parallel_emulators: Option<i64>,
    #[serde(default)]
    pub max_cpu_percent: Option<f64>,
    #[serde(default)]
    pub min_free_memory_mb: Option<i64>,
    #[serde(default)]
    pub idle_emulator_release_seconds: Option<i64>,
    #[serde(default)]
    pub selected_device_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceGroup {
    pub id: String,
    pub user_uuid_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub is_active: bool,
    pub member_device_ids: Vec<String>,
    pub member_count: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAssociationSummary {
    pub id: String,
    pub status: String,
    pub device_id: Option<String>,
    pub device_group_id: Option<String>,
    pub flow_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAssociations {
    pub device_id: String,
    pub group_ids: Vec<String>,
    pub groups: Vec<GroupSummary>,
    pub task_ids: Vec<String>,
    pub tasks: Vec<TaskAssociationSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupAssociations {
    pub group_id: String,
    pub member_device_ids: Vec<String>,
    pub task_ids: Vec<String>,
    pub tasks: Vec<TaskAssociationSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceGroupDetail {
    pub group: DeviceGroup,
    pub members: Vec<Device>,
    pub associations: GroupAssociations,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateDeviceGroupRequest {
    #[serde(default)]
    pub group_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub is_active: Option<bool>,
    #[serde(default)]
    pub member_device_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateDeviceGroupRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::domain::models::deserialize_double_option"
    )]
    pub description: Option<Option<String>>,
    #[serde(default)]
    pub is_active: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateDeviceRequest {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub is_active: Option<bool>,
    #[serde(default)]
    pub manual_selected: Option<bool>,
    #[serde(default)]
    pub automatic_allocation: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmIdentityAction {
    Link,
    Separate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmIdentityRequest {
    pub action: ConfirmIdentityAction,
    #[serde(default)]
    pub target_device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceActionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redact_input: bool,
    pub action: AdbAction,
    #[serde(default)]
    pub package_name: Option<String>,
    #[serde(default)]
    pub from_screen: Option<ScreenSnapshot>,
    #[serde(default)]
    pub to_screen: Option<ScreenSnapshot>,
    #[serde(default)]
    pub from_screen_id: Option<String>,
    #[serde(default)]
    pub to_screen_id: Option<String>,
    #[serde(default)]
    pub selector: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceActionResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub device_id: String,
    pub endpoint: String,
    pub transport_type: String,
    pub output: AdbActionOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoverDevicesResult {
    pub discovered_count: usize,
    pub merged_count: usize,
    pub pending_confirmation_count: usize,
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairWifiResponse {
    pub pair: AdbPairResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect: Option<AdbConnectResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmulatorListResult {
    pub avds: Vec<AvdInfo>,
    pub capacity: HostCapacity,
    pub policy_max_parallel_emulators: i64,
    pub policy_mode: AllocationMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSelectionResult {
    pub device: Option<Device>,
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct RegisterBrowserRequest {
    pub display_name: String,
}

#[derive(Debug, Deserialize)]
pub struct BrowserActionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redact_input: bool,
    pub action_type: String,
    #[serde(default)]
    pub selector: Value,
    #[serde(default)]
    pub params: Value,
}
