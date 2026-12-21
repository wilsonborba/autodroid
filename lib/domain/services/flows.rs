use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use thiserror::Error;
use uuid::Uuid;

use crate::core::logs::Redactor;
use crate::dal::DbPool;
use crate::dal::local::adb::AdbAction;
use crate::domain::models::{
    ActionOutcomeKind, ComposeChildPlan, ComposeRunPlan, ComposeRunRequest, CreateFlowRequest,
    CreateFlowStepRequest, CreateSharedStepRequest, ExecuteFlowRequest, ExecutedStepOutcome,
    FlowInputSpec, FlowStep, NavigateRouteRequest, PlannedStep, RecordObservationResult,
    RecordedScreen, RoutePlanRequest, RoutePlanResult, SavedFlow, ScreenObservation,
    ScreenSnapshot, SharedStep, SingleActionRequest, SingleRequestExecutionResult,
    UpdateFlowRequest, UpdateSharedStepRequest, WaitScreenOutcome,
};
use crate::domain::services::devices::{
    DeviceService, DeviceServiceError, browser_flow_params, browser_origin, browser_replay_allowed,
    is_browser,
};
use crate::domain::services::planner::{PlannerError, RoutePlanner, WeightedDijkstraPlanner};
use crate::domain::services::recording::{
    RecordingError, RecordingService, compute_screen_fingerprint, match_screen, redact_json_value,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct DriverActionAck {
    pub duration_ms: i64,
    pub recovery_ms: i64,
    pub immediate_screen: Option<ScreenSnapshot>,
}

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("device command failed: {0}")]
    CommandFailed(String),

    #[error("screen capture unavailable: {0}")]
    CaptureFailed(String),

    #[error("app switch failed: {0}")]
    AppSwitchFailed(String),
}

fn browser_gate(device_id: &str, ack: &DriverActionAck) -> Option<String> {
    if !is_browser(device_id) {
        return None;
    }
    ack.immediate_screen.as_ref()?.metadata["gate"]
        .as_str()
        .map(str::to_owned)
}

pub trait DeviceDriver: Send + Sync {
    fn execute_action<'a>(
        &'a self,
        device_id: &'a str,
        package_name: &'a str,
        action_type: &'a str,
        selector: &'a Value,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<DriverActionAck, DriverError>>;

    fn capture_screen<'a>(
        &'a self,
        device_id: &'a str,
        expected_package: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<ScreenSnapshot>, DriverError>>;

    fn current_app_package<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, DriverError>>;

    fn launch_app<'a>(
        &'a self,
        device_id: &'a str,
        package_name: &'a str,
    ) -> BoxFuture<'a, Result<(), DriverError>>;
}

#[derive(Clone)]
pub struct AdbDeviceDriver {
    devices: DeviceService,
}

impl AdbDeviceDriver {
    pub fn new(devices: DeviceService) -> Self {
        Self { devices }
    }
}

fn map_device_err(err: DeviceServiceError) -> DriverError {
    match err {
        DeviceServiceError::NotFound(m)
        | DeviceServiceError::Conflict(m)
        | DeviceServiceError::BadRequest(m)
        | DeviceServiceError::External(m)
        | DeviceServiceError::Database(m) => DriverError::CommandFailed(m),
    }
}

fn json_i32(val: Option<&Value>) -> Option<i32> {
    val.and_then(|v| v.as_i64())
        .and_then(|n| i32::try_from(n).ok())
}

fn json_u32(val: Option<&Value>) -> Option<u32> {
    val.and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
}

fn flow_action_to_adb(
    action_type: &str,
    selector: &Value,
    params: &Value,
    fallback_package: &str,
) -> Result<AdbAction, DriverError> {
    let coord = |key: &str| -> Option<i32> {
        json_i32(params.get(key)).or_else(|| json_i32(selector.get(key)))
    };
    let str_param = |key: &str| -> Option<String> {
        params
            .get(key)
            .or_else(|| selector.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };

    match action_type.trim().to_ascii_lowercase().as_str() {
        "tap" => Ok(AdbAction::Tap {
            x: coord("x").unwrap_or(0),
            y: coord("y").unwrap_or(0),
        }),
        "long_press" => Ok(AdbAction::LongPress {
            x: coord("x").unwrap_or(0),
            y: coord("y").unwrap_or(0),
            duration_ms: json_u32(params.get("duration_ms")),
        }),
        "double_tap" => Ok(AdbAction::DoubleTap {
            x: coord("x").unwrap_or(0),
            y: coord("y").unwrap_or(0),
            interval_ms: json_u32(params.get("interval_ms")),
        }),
        "swipe" => Ok(AdbAction::Swipe {
            x1: coord("x1").unwrap_or(0),
            y1: coord("y1").unwrap_or(0),
            x2: coord("x2").unwrap_or(0),
            y2: coord("y2").unwrap_or(0),
            duration_ms: json_u32(params.get("duration_ms")),
        }),
        "drag" => Ok(AdbAction::Drag {
            x1: coord("x1").unwrap_or(0),
            y1: coord("y1").unwrap_or(0),
            x2: coord("x2").unwrap_or(0),
            y2: coord("y2").unwrap_or(0),
            duration_ms: json_u32(params.get("duration_ms")),
        }),
        "type_text" => {
            let text = str_param("text")
                .or_else(|| str_param("body"))
                .or_else(|| str_param("query"))
                .or_else(|| str_param("value"))
                .unwrap_or_default();
            if text.is_empty() {
                return Err(DriverError::CommandFailed(
                    "type_text requires a non-empty text parameter".to_owned(),
                ));
            }
            Ok(AdbAction::TypeText { text })
        }
        "clear_text" => Ok(AdbAction::ClearText),
        "keyevent" => Ok(AdbAction::Keyevent {
            keycode: str_param("keycode").unwrap_or_else(|| "KEYCODE_ENTER".to_owned()),
        }),
        "keycombination" => {
            let keycodes = params
                .get("keycodes")
                .or_else(|| selector.get("keycodes"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            item.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .or_else(|| item.as_i64().map(|n| n.to_string()))
                        })
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();
            Ok(AdbAction::Keycombination { keycodes })
        }
        "back" => Ok(AdbAction::Back),
        "home" => Ok(AdbAction::Home),
        "recents" => Ok(AdbAction::Recents),
        "launch_app" => Ok(AdbAction::LaunchApp {
            package_name: str_param("package_name").unwrap_or_else(|| fallback_package.to_owned()),
            activity: str_param("activity"),
        }),
        "stop_app" => Ok(AdbAction::StopApp {
            package_name: str_param("package_name").unwrap_or_else(|| fallback_package.to_owned()),
        }),
        "list_apps" => Ok(AdbAction::ListApps {
            include_system: params.get("include_system").and_then(|v| v.as_bool()),
        }),
        "push_file" => Ok(AdbAction::PushFile {
            local_path: str_param("local_path").unwrap_or_default(),
            remote_path: str_param("remote_path").unwrap_or_default(),
            scan_media: params
                .get("scan_media")
                .or_else(|| selector.get("scan_media"))
                .and_then(|v| v.as_bool()),
        }),
        "dump_hierarchy" => Ok(AdbAction::DumpHierarchy),
        "screen_capture" => Ok(AdbAction::ScreenCapture),
        other => Err(DriverError::CommandFailed(format!(
            "unsupported ADB action type '{other}'"
        ))),
    }
}

impl DeviceDriver for AdbDeviceDriver {
    fn execute_action<'a>(
        &'a self,
        device_id: &'a str,
        package_name: &'a str,
        action_type: &'a str,
        selector: &'a Value,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<DriverActionAck, DriverError>> {
        Box::pin(async move {
            if is_browser(device_id) {
                self.devices
                    .check_browser_takeover(device_id, action_type)
                    .await
                    .map_err(map_device_err)?;
                let started = Instant::now();
                let (action_type, browser_params) = if action_type == "launch_app" {
                    ("navigate", json!({"url":package_name}))
                } else {
                    (
                        action_type,
                        browser_flow_params(params.clone(), package_name),
                    )
                };
                let result = self
                    .devices
                    .browser_dispatch(device_id, action_type, selector, &browser_params)
                    .await
                    .map_err(map_device_err)?;
                return Ok(DriverActionAck {
                    duration_ms: started.elapsed().as_millis().max(1) as i64,
                    recovery_ms: 0,
                    immediate_screen: Some(result.screen),
                });
            }
            let (device, endpoint, _) = self
                .devices
                .resolve_authorized_endpoint(device_id)
                .await
                .map_err(map_device_err)?;
            let adb_action = flow_action_to_adb(action_type, selector, params, package_name)?;
            let started = Instant::now();
            let out = self
                .devices
                .adb()
                .execute_action(&endpoint, &adb_action)
                .await
                .map_err(|e| DriverError::CommandFailed(e.to_string()))?;
            let duration_ms = (started.elapsed().as_millis() as i64).max(1);
            if !out.success {
                return Err(DriverError::CommandFailed(format!(
                    "ADB action '{action_type}' did not succeed"
                )));
            }
            let immediate_screen = if matches!(adb_action, AdbAction::DumpHierarchy) {
                if let Some(xml) = out.hierarchy_xml {
                    let fg = self
                        .devices
                        .adb()
                        .get_foreground_app(&endpoint)
                        .await
                        .ok()
                        .flatten();
                    Some(ScreenSnapshot {
                        package_name: fg
                            .as_ref()
                            .map(|(p, _)| p.clone())
                            .unwrap_or_else(|| package_name.to_owned()),
                        activity_name: fg.and_then(|(_, a)| a),
                        title: None,
                        elements: crate::domain::services::recording::parse_elements_from_xml(&xml),
                        hierarchy_xml: Some(xml),
                        app_version: None,
                        android_version: device.android_version,
                        device_id: Some(device.id),
                        metadata: json!({ "source": "adb_device_driver" }),
                    })
                } else {
                    None
                }
            } else {
                None
            };

            Ok(DriverActionAck {
                duration_ms,
                recovery_ms: 0,
                immediate_screen,
            })
        })
    }

    fn capture_screen<'a>(
        &'a self,
        device_id: &'a str,
        expected_package: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<ScreenSnapshot>, DriverError>> {
        Box::pin(async move {
            self.devices
                .capture_screen_snapshot(device_id, expected_package)
                .await
                .map_err(|e| DriverError::CaptureFailed(e.to_string()))
        })
    }

    fn current_app_package<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, DriverError>> {
        Box::pin(async move {
            let fg = self
                .devices
                .get_foreground_app(device_id)
                .await
                .map_err(map_device_err)?;
            Ok(fg.map(|(pkg, _)| pkg))
        })
    }

    fn launch_app<'a>(
        &'a self,
        device_id: &'a str,
        package_name: &'a str,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if is_browser(device_id) {
                self.devices
                    .check_browser_takeover(device_id, "navigate")
                    .await
                    .map_err(map_device_err)?;
                self.devices
                    .browser_action(
                        device_id,
                        "navigate",
                        &Value::Null,
                        &json!({"url":package_name}),
                    )
                    .await
                    .map_err(map_device_err)?;
                return Ok(());
            }
            let (_device, endpoint, _) = self
                .devices
                .resolve_authorized_endpoint(device_id)
                .await
                .map_err(map_device_err)?;
            let action = AdbAction::LaunchApp {
                package_name: package_name.to_owned(),
                activity: None,
            };
            self.devices
                .adb()
                .execute_action(&endpoint, &action)
                .await
                .map_err(|e| DriverError::AppSwitchFailed(e.to_string()))?;
            Ok(())
        })
    }
}

pub mod test_helpers {
    use std::sync::Mutex;
    use std::time::Duration;

    use serde_json::Value;

    use super::{BoxFuture, DeviceDriver, DriverActionAck, DriverError};
    use crate::domain::models::{ScreenSnapshot, SimulatedStepOutcome};

    pub struct ScriptedDeviceDriver {
        outcomes: Mutex<Vec<SimulatedStepOutcome>>,
        current_app: Mutex<Option<String>>,
        last_snapshot: Mutex<Option<ScreenSnapshot>>,
        app_switch_override: Mutex<Option<String>>,
    }

    impl ScriptedDeviceDriver {
        pub fn from_outcomes(outcomes: Vec<SimulatedStepOutcome>) -> Self {
            let mut reversed = outcomes;
            reversed.reverse();
            Self {
                outcomes: Mutex::new(reversed),
                current_app: Mutex::new(None),
                last_snapshot: Mutex::new(None),
                app_switch_override: Mutex::new(None),
            }
        }

        pub fn with_initial_app(mut self, package_name: impl Into<String>) -> Self {
            self.current_app = Mutex::new(Some(package_name.into()));
            self
        }

        pub fn with_forced_active_app(self, package_name: impl Into<String>) -> Self {
            *self.app_switch_override.lock().expect("lock") = Some(package_name.into());
            self
        }
    }

    impl DeviceDriver for ScriptedDeviceDriver {
        fn execute_action<'a>(
            &'a self,
            _device_id: &'a str,
            package_name: &'a str,
            _action_type: &'a str,
            _selector: &'a Value,
            _params: &'a Value,
        ) -> BoxFuture<'a, Result<DriverActionAck, DriverError>> {
            Box::pin(async move {
                let next = self.outcomes.lock().expect("lock").pop();
                if let Some(sim) = next {
                    if sim.delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(sim.delay_ms)).await;
                    }
                    if sim.command_failed {
                        return Err(DriverError::CommandFailed(
                            sim.error_message
                                .unwrap_or_else(|| "simulated driver command failure".to_owned()),
                        ));
                    }
                    if let Some(pkg) = sim.package_name.clone() {
                        *self.current_app.lock().expect("lock") = Some(pkg);
                    } else {
                        *self.current_app.lock().expect("lock") = Some(package_name.to_owned());
                    }
                    *self.last_snapshot.lock().expect("lock") = sim.observed_screen.clone();
                    Ok(DriverActionAck {
                        duration_ms: sim.delay_ms.max(1) as i64,
                        recovery_ms: sim.recovery_ms,
                        immediate_screen: sim.observed_screen,
                    })
                } else {
                    *self.current_app.lock().expect("lock") = Some(package_name.to_owned());
                    *self.last_snapshot.lock().expect("lock") = None;
                    Ok(DriverActionAck {
                        duration_ms: 1,
                        recovery_ms: 0,
                        immediate_screen: None,
                    })
                }
            })
        }

        fn capture_screen<'a>(
            &'a self,
            _device_id: &'a str,
            _expected_package: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Option<ScreenSnapshot>, DriverError>> {
            Box::pin(async move { Ok(self.last_snapshot.lock().expect("lock").clone()) })
        }

        fn current_app_package<'a>(
            &'a self,
            _device_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, DriverError>> {
            Box::pin(async move {
                if let Some(forced) = self.app_switch_override.lock().expect("lock").clone() {
                    return Ok(Some(forced));
                }
                Ok(self.current_app.lock().expect("lock").clone())
            })
        }

        fn launch_app<'a>(
            &'a self,
            _device_id: &'a str,
            package_name: &'a str,
        ) -> BoxFuture<'a, Result<(), DriverError>> {
            Box::pin(async move {
                if self.app_switch_override.lock().expect("lock").is_some() {
                    return Ok(());
                }
                *self.current_app.lock().expect("lock") = Some(package_name.to_owned());
                Ok(())
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingInputDetail {
    pub input_key: String,
    pub branch_name: Option<String>,
    pub input_type: String,
}

#[derive(Debug, Error)]
pub enum FlowError {
    #[error("validation error: {0}")]
    Validation(String),

    #[error("missing required inputs for flow '{flow_name}' ({flow_id})")]
    MissingRequiredInputs {
        flow_id: String,
        flow_name: String,
        missing: Vec<MissingInputDetail>,
    },

    #[error("not found: {0}")]
    NotFound(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("planner error: {0}")]
    Planner(#[from] PlannerError),

    #[error("recording error: {0}")]
    Recording(#[from] RecordingError),

    #[error("database error: {0}")]
    Database(String),
}

impl From<sqlx::Error> for FlowError {
    fn from(err: sqlx::Error) -> Self {
        let msg = err.to_string();
        if msg.contains("UNIQUE constraint") || msg.contains("duplicate key") {
            Self::Conflict(msg)
        } else {
            Self::Database(msg)
        }
    }
}

fn validate_input_value_type(spec: &FlowInputSpec, val: &Value) -> Result<(), FlowError> {
    let ty = spec.input_type.trim().to_ascii_lowercase();
    let ok = match ty.as_str() {
        "string" => val.is_string(),
        "boolean" | "bool" => val.is_boolean(),
        "integer" | "int" => val.as_i64().is_some() || val.as_u64().is_some(),
        "number" | "float" => val.is_number(),
        "json" | "object" | "array" | "" => !val.is_null(),
        _ => !val.is_null(),
    };
    if !ok {
        return Err(FlowError::Validation(format!(
            "input '{}' expects type '{}'",
            spec.input_key, spec.input_type
        )));
    }
    Ok(())
}

pub fn validate_flow_inputs(
    flow: &SavedFlow,
    supplied: &Value,
    active_branches: Option<&[String]>,
) -> Result<Value, FlowError> {
    let mut resolved = match supplied {
        Value::Object(map) => map.clone(),
        Value::Null => serde_json::Map::new(),
        _ => {
            return Err(FlowError::Validation(
                "inputs payload must be a JSON object".to_owned(),
            ));
        }
    };

    let mut missing = Vec::new();

    for spec in &flow.inputs {
        let applies = match (&spec.branch_name, active_branches) {
            (None, _) => true,
            (Some(_), None) => true,
            (Some(branch), Some(branches)) => branches.iter().any(|b| b == branch),
        };
        if !applies {
            continue;
        }

        let present_val = resolved.get(&spec.input_key).and_then(|v| match v {
            Value::Null => None,
            Value::String(s) if spec.input_type == "string" && s.trim().is_empty() => None,
            other => Some(other.clone()),
        });

        if let Some(val) = present_val {
            validate_input_value_type(spec, &val)?;
            resolved.insert(spec.input_key.clone(), val);
            continue;
        }

        if let Some(default_val) = &spec.default_value
            && !default_val.is_null()
        {
            validate_input_value_type(spec, default_val)?;
            resolved.insert(spec.input_key.clone(), default_val.clone());
            continue;
        }

        if spec.is_required {
            missing.push(MissingInputDetail {
                input_key: spec.input_key.clone(),
                branch_name: spec.branch_name.clone(),
                input_type: spec.input_type.clone(),
            });
        }
    }

    if !missing.is_empty() {
        return Err(FlowError::MissingRequiredInputs {
            flow_id: flow.id.clone(),
            flow_name: flow.name.clone(),
            missing,
        });
    }

    Ok(Value::Object(resolved))
}

fn collect_flow_secrets(flow: &SavedFlow, resolved_inputs: &Value) -> Vec<String> {
    let Some(map) = resolved_inputs.as_object() else {
        return Vec::new();
    };
    let mut secrets = Vec::new();
    for spec in &flow.inputs {
        if !spec.is_secret {
            continue;
        }
        if let Some(val) = map.get(&spec.input_key) {
            match val {
                Value::String(s) if !s.is_empty() => secrets.push(s.clone()),
                Value::Number(n) => secrets.push(n.to_string()),
                Value::Bool(b) => secrets.push(b.to_string()),
                Value::Null => {}
                other => secrets.push(other.to_string()),
            }
        }
    }
    secrets
}

fn substitute_value(val: &Value, inputs: &Value) -> Value {
    let Some(map) = inputs.as_object() else {
        return val.clone();
    };
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with("{{") && trimmed.ends_with("}}") {
                let key = trimmed[2..trimmed.len() - 2].trim();
                if let Some(replacement) = map.get(key) {
                    return replacement.clone();
                }
            }
            let mut out = s.clone();
            for (k, v) in map {
                let token = format!("{{{{{k}}}}}");
                if out.contains(&token) {
                    let rep = match v {
                        Value::String(inner) => inner.clone(),
                        other => other.to_string(),
                    };
                    out = out.replace(&token, &rep);
                }
            }
            Value::String(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|i| substitute_value(i, inputs)).collect())
        }
        Value::Object(obj) => {
            let mut out = serde_json::Map::new();
            for (k, v) in obj {
                out.insert(k.clone(), substitute_value(v, inputs));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub async fn wait_for_expected_screen(
    driver: &dyn DeviceDriver,
    device_id: &str,
    package_name: &str,
    expected_screen: &RecordedScreen,
    timeout_ms: u64,
    poll_interval_ms: u64,
) -> WaitScreenOutcome {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(timeout_ms.max(1));
    let interval = Duration::from_millis(poll_interval_ms.max(1));
    let mut polls = 0_usize;
    let mut last_snapshot: Option<ScreenSnapshot> = None;

    loop {
        polls += 1;
        if let Ok(Some(snap)) = driver.capture_screen(device_id, Some(package_name)).await {
            if let Some(matched) = match_screen(&snap, std::slice::from_ref(expected_screen)) {
                return WaitScreenOutcome::Matched {
                    snapshot: snap,
                    similarity: matched.similarity,
                    elapsed_ms: start.elapsed().as_millis() as i64,
                    polls,
                };
            }
            last_snapshot = Some(snap);
        }

        let now = Instant::now();
        if now >= deadline {
            let elapsed_ms = start.elapsed().as_millis() as i64;
            return if let Some(snap) = last_snapshot {
                WaitScreenOutcome::WrongScreen {
                    snapshot: snap,
                    elapsed_ms,
                    polls,
                }
            } else {
                WaitScreenOutcome::Timeout {
                    last_snapshot: None,
                    elapsed_ms,
                    polls,
                }
            };
        }

        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(interval.min(remaining)).await;
    }
}

fn slugify(raw: &str, fallback_prefix: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let suffix = &Uuid::new_v4().to_string()[..8];
    if trimmed.is_empty() {
        format!("{fallback_prefix}-{suffix}")
    } else {
        format!("{trimmed}-{suffix}")
    }
}

#[derive(Clone)]
pub struct FlowService {
    db: DbPool,
    recording: RecordingService,
    redactor: Redactor,
}

impl FlowService {
    pub fn new(db: DbPool) -> Self {
        let redactor = Redactor::default();
        let recording = RecordingService::with_redactor(db.clone(), redactor.clone());
        Self {
            db,
            recording,
            redactor,
        }
    }

    pub fn with_redactor(db: DbPool, redactor: Redactor) -> Self {
        let recording = RecordingService::with_redactor(db.clone(), redactor.clone());
        Self {
            db,
            recording,
            redactor,
        }
    }

    pub fn recording(&self) -> &RecordingService {
        &self.recording
    }

    pub async fn create_shared_step(
        &self,
        req: &CreateSharedStepRequest,
    ) -> Result<SharedStep, FlowError> {
        if req.name.trim().is_empty() {
            return Err(FlowError::Validation("step name is required".to_owned()));
        }
        if req.action_type.trim().is_empty() {
            return Err(FlowError::Validation("action_type is required".to_owned()));
        }
        let id = Uuid::new_v4().to_string();
        let slug = req
            .slug
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| slugify(&req.name, "step"));
        let now = Utc::now();

        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = now.to_rfc3339();
                let sel_str = serde_json::to_string(&req.selector)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                let params_str = serde_json::to_string(&req.params)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    INSERT INTO shared_steps (
                        id, user_uuid_id, slug, name, description, package_name,
                        action_type, selector_json, params_json, is_dangerous, created_at, updated_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(&id)
                .bind(&req.user_uuid_id)
                .bind(&slug)
                .bind(&req.name)
                .bind(&req.description)
                .bind(&req.package_name)
                .bind(&req.action_type)
                .bind(&sel_str)
                .bind(&params_str)
                .bind(if req.is_dangerous { 1_i64 } else { 0_i64 })
                .bind(&ts)
                .bind(&ts)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    INSERT INTO shared_steps (
                        id, user_uuid_id, slug, name, description, package_name,
                        action_type, selector_json, params_json, is_dangerous, created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                    "#,
                )
                .bind(&id)
                .bind(&req.user_uuid_id)
                .bind(&slug)
                .bind(&req.name)
                .bind(&req.description)
                .bind(&req.package_name)
                .bind(&req.action_type)
                .bind(sqlx::types::Json(&req.selector))
                .bind(sqlx::types::Json(&req.params))
                .bind(req.is_dangerous)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.get_shared_step(&id).await
    }

    pub async fn get_shared_step(&self, step_id: &str) -> Result<SharedStep, FlowError> {
        let maybe = match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           action_type, selector_json, params_json, is_dangerous, created_at, updated_at
                    FROM shared_steps WHERE id = ?
                    "#,
                )
                .bind(step_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_shared_step_sqlite(&r)).transpose()?
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           action_type, selector_json, params_json, is_dangerous, created_at, updated_at
                    FROM shared_steps WHERE id = $1
                    "#,
                )
                .bind(step_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_shared_step_pg(&r)).transpose()?
            }
        };

        maybe.ok_or_else(|| FlowError::NotFound(format!("shared step '{step_id}' not found")))
    }

    pub async fn list_shared_steps(
        &self,
        app_package: Option<&str>,
        q: Option<&str>,
    ) -> Result<Vec<SharedStep>, FlowError> {
        let all = match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           action_type, selector_json, params_json, is_dangerous, created_at, updated_at
                    FROM shared_steps
                    ORDER BY name ASC, id ASC
                    "#,
                )
                .fetch_all(pool)
                .await?;
                rows.iter()
                    .map(parse_shared_step_sqlite)
                    .collect::<Result<Vec<_>, _>>()?
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           action_type, selector_json, params_json, is_dangerous, created_at, updated_at
                    FROM shared_steps
                    ORDER BY name ASC, id ASC
                    "#,
                )
                .fetch_all(pool)
                .await?;
                rows.iter()
                    .map(parse_shared_step_pg)
                    .collect::<Result<Vec<_>, _>>()?
            }
        };

        let q_lower = q
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let mut filtered: Vec<SharedStep> = all
            .into_iter()
            .filter(|step| {
                if let Some(pkg) = app_package
                    && !pkg.trim().is_empty()
                    && step.package_name.as_deref() != Some(pkg)
                {
                    return false;
                }
                if let Some(ref query) = q_lower {
                    return step.name.to_ascii_lowercase().contains(query)
                        || step.slug.to_ascii_lowercase().contains(query);
                }
                true
            })
            .collect();

        if let Some(ref query) = q_lower {
            filtered.sort_by(|a, b| {
                let a_exact =
                    a.name.eq_ignore_ascii_case(query) || a.slug.eq_ignore_ascii_case(query);
                let b_exact =
                    b.name.eq_ignore_ascii_case(query) || b.slug.eq_ignore_ascii_case(query);
                b_exact
                    .cmp(&a_exact)
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }

        Ok(filtered)
    }

    pub async fn update_shared_step(
        &self,
        step_id: &str,
        req: &UpdateSharedStepRequest,
    ) -> Result<SharedStep, FlowError> {
        let mut current = self.get_shared_step(step_id).await?;
        if let Some(name) = &req.name {
            if name.trim().is_empty() {
                return Err(FlowError::Validation(
                    "step name cannot be empty".to_owned(),
                ));
            }
            current.name = name.clone();
        }
        if let Some(desc) = &req.description {
            current.description = Some(desc.clone());
        }
        if let Some(pkg) = &req.package_name {
            current.package_name = Some(pkg.clone());
        }
        if let Some(act) = &req.action_type {
            current.action_type = act.clone();
        }
        if let Some(sel) = &req.selector {
            current.selector = sel.clone();
        }
        if let Some(params) = &req.params {
            current.params = params.clone();
        }
        if let Some(dangerous) = req.is_dangerous {
            current.is_dangerous = dangerous;
        }
        let now = Utc::now();

        match &self.db {
            DbPool::Sqlite(pool) => {
                let sel_str = serde_json::to_string(&current.selector)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                let params_str = serde_json::to_string(&current.params)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    UPDATE shared_steps
                    SET name = ?, description = ?, package_name = ?, action_type = ?,
                        selector_json = ?, params_json = ?, is_dangerous = ?, updated_at = ?
                    WHERE id = ?
                    "#,
                )
                .bind(&current.name)
                .bind(&current.description)
                .bind(&current.package_name)
                .bind(&current.action_type)
                .bind(&sel_str)
                .bind(&params_str)
                .bind(if current.is_dangerous { 1_i64 } else { 0_i64 })
                .bind(now.to_rfc3339())
                .bind(step_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    UPDATE shared_steps
                    SET name = $1, description = $2, package_name = $3, action_type = $4,
                        selector_json = $5, params_json = $6, is_dangerous = $7, updated_at = $8
                    WHERE id = $9
                    "#,
                )
                .bind(&current.name)
                .bind(&current.description)
                .bind(&current.package_name)
                .bind(&current.action_type)
                .bind(sqlx::types::Json(&current.selector))
                .bind(sqlx::types::Json(&current.params))
                .bind(current.is_dangerous)
                .bind(now)
                .bind(step_id)
                .execute(pool)
                .await?;
            }
        }

        self.get_shared_step(step_id).await
    }

    pub async fn delete_shared_step(&self, step_id: &str) -> Result<(), FlowError> {
        let affected = match &self.db {
            DbPool::Sqlite(pool) => sqlx::query("DELETE FROM shared_steps WHERE id = ?")
                .bind(step_id)
                .execute(pool)
                .await?
                .rows_affected(),
            DbPool::Postgres(pool) => sqlx::query("DELETE FROM shared_steps WHERE id = $1")
                .bind(step_id)
                .execute(pool)
                .await?
                .rows_affected(),
        };
        if affected == 0 {
            return Err(FlowError::NotFound(format!(
                "shared step '{step_id}' not found"
            )));
        }
        Ok(())
    }

    pub async fn create_flow(&self, req: &CreateFlowRequest) -> Result<SavedFlow, FlowError> {
        if req.name.trim().is_empty() {
            return Err(FlowError::Validation("flow name is required".to_owned()));
        }
        if req.package_name.trim().is_empty() {
            return Err(FlowError::Validation("package_name is required".to_owned()));
        }

        let flow_id = Uuid::new_v4().to_string();
        let slug = req
            .slug
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| slugify(&req.name, "flow"));
        let now = Utc::now();

        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = now.to_rfc3339();
                let cfg_str = serde_json::to_string(&req.config)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    INSERT INTO saved_flows (
                        id, user_uuid_id, slug, name, description, package_name,
                        version, is_active, allow_dangerous_actions, config_json,
                        created_at, updated_at
                    ) VALUES (?, ?, ?, ?, ?, ?, 1, 1, ?, ?, ?, ?)
                    "#,
                )
                .bind(&flow_id)
                .bind(&req.user_uuid_id)
                .bind(&slug)
                .bind(&req.name)
                .bind(&req.description)
                .bind(&req.package_name)
                .bind(if req.allow_dangerous_actions {
                    1_i64
                } else {
                    0_i64
                })
                .bind(&cfg_str)
                .bind(&ts)
                .bind(&ts)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    INSERT INTO saved_flows (
                        id, user_uuid_id, slug, name, description, package_name,
                        version, is_active, allow_dangerous_actions, config_json,
                        created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, 1, TRUE, $7, $8, $9, $10)
                    "#,
                )
                .bind(&flow_id)
                .bind(&req.user_uuid_id)
                .bind(&slug)
                .bind(&req.name)
                .bind(&req.description)
                .bind(&req.package_name)
                .bind(req.allow_dangerous_actions)
                .bind(sqlx::types::Json(&req.config))
                .bind(now)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.replace_flow_steps(&flow_id, &req.steps, now).await?;
        self.replace_flow_inputs(&flow_id, &req.inputs, now).await?;
        self.get_flow(&flow_id).await
    }

    async fn replace_flow_steps(
        &self,
        flow_id: &str,
        steps: &[CreateFlowStepRequest],
        now: DateTime<Utc>,
    ) -> Result<(), FlowError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query("DELETE FROM flow_steps WHERE flow_id = ?")
                    .bind(flow_id)
                    .execute(pool)
                    .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query("DELETE FROM flow_steps WHERE flow_id = $1")
                    .bind(flow_id)
                    .execute(pool)
                    .await?;
            }
        }

        for (idx, step) in steps.iter().enumerate() {
            let step_id = Uuid::new_v4().to_string();
            let order = step.step_order.unwrap_or((idx + 1) as i32);

            let (mut action_type, mut selector, mut params, mut is_dangerous) = (
                step.action_type.clone(),
                step.selector.clone(),
                step.params.clone(),
                step.is_dangerous,
            );
            if let Some(shared_id) = step.shared_step_id.as_deref() {
                let shared = self.get_shared_step(shared_id).await?;
                if action_type.trim().is_empty() {
                    action_type = shared.action_type;
                }
                if selector == json!({}) {
                    selector = shared.selector;
                }
                if params == json!({}) {
                    params = shared.params;
                }
                is_dangerous = is_dangerous || shared.is_dangerous;
            }

            match &self.db {
                DbPool::Sqlite(pool) => {
                    let ts = now.to_rfc3339();
                    let sel_str = serde_json::to_string(&selector)
                        .map_err(|e| FlowError::Validation(e.to_string()))?;
                    let params_str = serde_json::to_string(&params)
                        .map_err(|e| FlowError::Validation(e.to_string()))?;
                    sqlx::query(
                        r#"
                        INSERT INTO flow_steps (
                            id, flow_id, step_order, name, shared_step_id, child_flow_id,
                            action_type, selector_json, params_json, expected_screen_id,
                            timeout_ms, max_retries, is_dangerous, repeatable, created_at, updated_at
                        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                        "#,
                    )
                    .bind(&step_id)
                    .bind(flow_id)
                    .bind(order as i64)
                    .bind(&step.name)
                    .bind(&step.shared_step_id)
                    .bind(&step.child_flow_id)
                    .bind(&action_type)
                    .bind(&sel_str)
                    .bind(&params_str)
                    .bind(&step.expected_screen_id)
                    .bind(step.timeout_ms as i64)
                    .bind(step.max_retries as i64)
                    .bind(if is_dangerous { 1_i64 } else { 0_i64 })
                    .bind(if step.repeatable { 1_i64 } else { 0_i64 })
                    .bind(&ts)
                    .bind(&ts)
                    .execute(pool)
                    .await?;
                }
                DbPool::Postgres(pool) => {
                    sqlx::query(
                        r#"
                        INSERT INTO flow_steps (
                            id, flow_id, step_order, name, shared_step_id, child_flow_id,
                            action_type, selector_json, params_json, expected_screen_id,
                            timeout_ms, max_retries, is_dangerous, repeatable, created_at, updated_at
                        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
                        "#,
                    )
                    .bind(&step_id)
                    .bind(flow_id)
                    .bind(order)
                    .bind(&step.name)
                    .bind(&step.shared_step_id)
                    .bind(&step.child_flow_id)
                    .bind(&action_type)
                    .bind(sqlx::types::Json(&selector))
                    .bind(sqlx::types::Json(&params))
                    .bind(&step.expected_screen_id)
                    .bind(step.timeout_ms)
                    .bind(step.max_retries)
                    .bind(is_dangerous)
                    .bind(step.repeatable)
                    .bind(now)
                    .bind(now)
                    .execute(pool)
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn replace_flow_inputs(
        &self,
        flow_id: &str,
        inputs: &[FlowInputSpec],
        now: DateTime<Utc>,
    ) -> Result<(), FlowError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query("DELETE FROM flow_inputs WHERE flow_id = ?")
                    .bind(flow_id)
                    .execute(pool)
                    .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query("DELETE FROM flow_inputs WHERE flow_id = $1")
                    .bind(flow_id)
                    .execute(pool)
                    .await?;
            }
        }

        for input in inputs {
            if input.input_key.trim().is_empty() {
                return Err(FlowError::Validation(
                    "input_key cannot be empty".to_owned(),
                ));
            }
            let input_id = Uuid::new_v4().to_string();
            match &self.db {
                DbPool::Sqlite(pool) => {
                    let ts = now.to_rfc3339();
                    let def_str = input
                        .default_value
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|e| FlowError::Validation(e.to_string()))?;
                    sqlx::query(
                        r#"
                        INSERT INTO flow_inputs (
                            id, flow_id, input_key, input_type, is_required, is_secret,
                            default_value_json, branch_name, description, created_at, updated_at
                        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                        "#,
                    )
                    .bind(&input_id)
                    .bind(flow_id)
                    .bind(&input.input_key)
                    .bind(&input.input_type)
                    .bind(if input.is_required { 1_i64 } else { 0_i64 })
                    .bind(if input.is_secret { 1_i64 } else { 0_i64 })
                    .bind(def_str)
                    .bind(&input.branch_name)
                    .bind(&input.description)
                    .bind(&ts)
                    .bind(&ts)
                    .execute(pool)
                    .await?;
                }
                DbPool::Postgres(pool) => {
                    sqlx::query(
                        r#"
                        INSERT INTO flow_inputs (
                            id, flow_id, input_key, input_type, is_required, is_secret,
                            default_value_json, branch_name, description, created_at, updated_at
                        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                        "#,
                    )
                    .bind(&input_id)
                    .bind(flow_id)
                    .bind(&input.input_key)
                    .bind(&input.input_type)
                    .bind(input.is_required)
                    .bind(input.is_secret)
                    .bind(input.default_value.as_ref().map(sqlx::types::Json))
                    .bind(&input.branch_name)
                    .bind(&input.description)
                    .bind(now)
                    .bind(now)
                    .execute(pool)
                    .await?;
                }
            }
        }
        Ok(())
    }

    pub async fn get_flow(&self, flow_id: &str) -> Result<SavedFlow, FlowError> {
        let mut flow = match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           version, is_active, allow_dangerous_actions, config_json,
                           created_at, updated_at
                    FROM saved_flows WHERE id = ?
                    "#,
                )
                .bind(flow_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_flow_sqlite(&r)).transpose()?
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           version, is_active, allow_dangerous_actions, config_json,
                           created_at, updated_at
                    FROM saved_flows WHERE id = $1
                    "#,
                )
                .bind(flow_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_flow_pg(&r)).transpose()?
            }
        }
        .ok_or_else(|| FlowError::NotFound(format!("flow '{flow_id}' not found")))?;

        flow.steps = self.list_flow_steps(flow_id).await?;
        flow.inputs = self.list_flow_inputs(flow_id).await?;
        Ok(flow)
    }

    async fn list_flow_steps(&self, flow_id: &str) -> Result<Vec<FlowStep>, FlowError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, flow_id, step_order, name, shared_step_id, child_flow_id,
                           action_type, selector_json, params_json, expected_screen_id,
                           timeout_ms, max_retries, is_dangerous, repeatable, created_at, updated_at
                    FROM flow_steps
                    WHERE flow_id = ?
                    ORDER BY step_order ASC, id ASC
                    "#,
                )
                .bind(flow_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(parse_flow_step_sqlite).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, flow_id, step_order, name, shared_step_id, child_flow_id,
                           action_type, selector_json, params_json, expected_screen_id,
                           timeout_ms, max_retries, is_dangerous, repeatable, created_at, updated_at
                    FROM flow_steps
                    WHERE flow_id = $1
                    ORDER BY step_order ASC, id ASC
                    "#,
                )
                .bind(flow_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(parse_flow_step_pg).collect()
            }
        }
    }

    async fn list_flow_inputs(&self, flow_id: &str) -> Result<Vec<FlowInputSpec>, FlowError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, flow_id, input_key, input_type, is_required, is_secret,
                           default_value_json, branch_name, description, created_at, updated_at
                    FROM flow_inputs
                    WHERE flow_id = ?
                    ORDER BY input_key ASC, id ASC
                    "#,
                )
                .bind(flow_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(parse_flow_input_sqlite).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, flow_id, input_key, input_type, is_required, is_secret,
                           default_value_json, branch_name, description, created_at, updated_at
                    FROM flow_inputs
                    WHERE flow_id = $1
                    ORDER BY input_key ASC, id ASC
                    "#,
                )
                .bind(flow_id)
                .fetch_all(pool)
                .await?;
                rows.iter().map(parse_flow_input_pg).collect()
            }
        }
    }

    pub async fn list_flows(
        &self,
        app_package: Option<&str>,
        q: Option<&str>,
    ) -> Result<Vec<SavedFlow>, FlowError> {
        let base_flows = match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           version, is_active, allow_dangerous_actions, config_json,
                           created_at, updated_at
                    FROM saved_flows
                    ORDER BY name ASC, id ASC
                    "#,
                )
                .fetch_all(pool)
                .await?;
                rows.iter()
                    .map(parse_flow_sqlite)
                    .collect::<Result<Vec<_>, _>>()?
            }
            DbPool::Postgres(pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, slug, name, description, package_name,
                           version, is_active, allow_dangerous_actions, config_json,
                           created_at, updated_at
                    FROM saved_flows
                    ORDER BY name ASC, id ASC
                    "#,
                )
                .fetch_all(pool)
                .await?;
                rows.iter()
                    .map(parse_flow_pg)
                    .collect::<Result<Vec<_>, _>>()?
            }
        };

        let pkg_filter = app_package.map(str::trim).filter(|s| !s.is_empty());
        let q_lower = q
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut matched: Vec<SavedFlow> = base_flows
            .into_iter()
            .filter(|flow| {
                if let Some(pkg) = pkg_filter
                    && flow.package_name != pkg
                {
                    return false;
                }
                if let Some(ref query) = q_lower {
                    return flow.name.to_ascii_lowercase().contains(query)
                        || flow.slug.to_ascii_lowercase().contains(query);
                }
                true
            })
            .collect();

        if let Some(ref query) = q_lower {
            matched.sort_by(|a, b| {
                let a_exact =
                    a.name.eq_ignore_ascii_case(query) || a.slug.eq_ignore_ascii_case(query);
                let b_exact =
                    b.name.eq_ignore_ascii_case(query) || b.slug.eq_ignore_ascii_case(query);
                b_exact
                    .cmp(&a_exact)
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }

        for flow in &mut matched {
            flow.steps = self.list_flow_steps(&flow.id).await?;
            flow.inputs = self.list_flow_inputs(&flow.id).await?;
        }

        Ok(matched)
    }

    pub async fn update_flow(
        &self,
        flow_id: &str,
        req: &UpdateFlowRequest,
    ) -> Result<SavedFlow, FlowError> {
        let mut current = self.get_flow(flow_id).await?;
        if let Some(name) = &req.name {
            if name.trim().is_empty() {
                return Err(FlowError::Validation(
                    "flow name cannot be empty".to_owned(),
                ));
            }
            current.name = name.clone();
        }
        if let Some(desc) = &req.description {
            current.description = Some(desc.clone());
        }
        if let Some(pkg) = &req.package_name {
            if pkg.trim().is_empty() {
                return Err(FlowError::Validation(
                    "package_name cannot be empty".to_owned(),
                ));
            }
            current.package_name = pkg.clone();
        }
        if let Some(active) = req.is_active {
            current.is_active = active;
        }
        if let Some(dangerous) = req.allow_dangerous_actions {
            current.allow_dangerous_actions = dangerous;
        }
        if let Some(cfg) = &req.config {
            current.config = cfg.clone();
        }
        let now = Utc::now();
        let next_version = current.version + 1;

        match &self.db {
            DbPool::Sqlite(pool) => {
                let cfg_str = serde_json::to_string(&current.config)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    UPDATE saved_flows
                    SET name = ?, description = ?, package_name = ?, version = ?,
                        is_active = ?, allow_dangerous_actions = ?, config_json = ?, updated_at = ?
                    WHERE id = ?
                    "#,
                )
                .bind(&current.name)
                .bind(&current.description)
                .bind(&current.package_name)
                .bind(next_version as i64)
                .bind(if current.is_active { 1_i64 } else { 0_i64 })
                .bind(if current.allow_dangerous_actions {
                    1_i64
                } else {
                    0_i64
                })
                .bind(&cfg_str)
                .bind(now.to_rfc3339())
                .bind(flow_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    UPDATE saved_flows
                    SET name = $1, description = $2, package_name = $3, version = $4,
                        is_active = $5, allow_dangerous_actions = $6, config_json = $7, updated_at = $8
                    WHERE id = $9
                    "#,
                )
                .bind(&current.name)
                .bind(&current.description)
                .bind(&current.package_name)
                .bind(next_version)
                .bind(current.is_active)
                .bind(current.allow_dangerous_actions)
                .bind(sqlx::types::Json(&current.config))
                .bind(now)
                .bind(flow_id)
                .execute(pool)
                .await?;
            }
        }

        if let Some(steps) = &req.steps {
            self.replace_flow_steps(flow_id, steps, now).await?;
        }
        if let Some(inputs) = &req.inputs {
            self.replace_flow_inputs(flow_id, inputs, now).await?;
        }
        self.get_flow(flow_id).await
    }

    pub async fn delete_flow(&self, flow_id: &str) -> Result<(), FlowError> {
        let affected = match &self.db {
            DbPool::Sqlite(pool) => sqlx::query("DELETE FROM saved_flows WHERE id = ?")
                .bind(flow_id)
                .execute(pool)
                .await?
                .rows_affected(),
            DbPool::Postgres(pool) => sqlx::query("DELETE FROM saved_flows WHERE id = $1")
                .bind(flow_id)
                .execute(pool)
                .await?
                .rows_affected(),
        };
        if affected == 0 {
            return Err(FlowError::NotFound(format!("flow '{flow_id}' not found")));
        }
        Ok(())
    }

    pub async fn plan_route(&self, req: &RoutePlanRequest) -> Result<RoutePlanResult, FlowError> {
        let mut transitions = self
            .recording
            .list_transitions(Some(&req.package_name), None)
            .await?;
        if browser_origin(Some(&req.package_name)) {
            transitions.retain(|t| {
                t.repeatable
                    && !t.is_dangerous
                    && browser_replay_allowed(&t.action_type, &t.selector)
            });
        }
        let observations = self
            .recording
            .list_observations(Some(&req.package_name), None, 500)
            .await?;
        let planner = WeightedDijkstraPlanner::new();
        Ok(planner.plan(req, &transitions, &observations)?)
    }

    pub async fn plan_composed_flows(
        &self,
        req: &ComposeRunRequest,
    ) -> Result<ComposeRunPlan, FlowError> {
        let (plan, _) = self.build_composed_execution_plan(req).await?;
        Ok(plan)
    }

    async fn build_composed_execution_plan(
        &self,
        req: &ComposeRunRequest,
    ) -> Result<(ComposeRunPlan, HashMap<String, (Value, Vec<String>)>), FlowError> {
        if req.device_id.trim().is_empty() {
            return Err(FlowError::Validation("device_id is required".to_owned()));
        }
        if req.flows.is_empty() {
            return Err(FlowError::Validation(
                "at least one flow is required for composition".to_owned(),
            ));
        }

        let run_id = req
            .run_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let mut child_flows = Vec::with_capacity(req.flows.len());
        let mut total_steps = 0_usize;
        let mut app_switches = 0_usize;
        let mut prev_pkg: Option<String> = None;
        let mut flow_contexts: HashMap<String, (Value, Vec<String>)> = HashMap::new();

        for (idx, item) in req.flows.iter().enumerate() {
            let flow = self.get_flow(&item.flow_id).await?;
            let merged_inputs = merge_json_objects(&req.shared_inputs, &item.inputs);
            let validated =
                validate_flow_inputs(&flow, &merged_inputs, item.active_branches.as_deref())?;
            let secrets = collect_flow_secrets(&flow, &validated);
            flow_contexts.insert(flow.id.clone(), (validated.clone(), secrets));

            let mut visited = HashSet::new();
            visited.insert(flow.id.clone());
            let mut expanded: Vec<(String, String, FlowStep)> = Vec::new();
            self.expand_and_validate_child_flows(
                &flow,
                &merged_inputs,
                item.active_branches.as_deref(),
                &mut expanded,
                &mut visited,
                &mut flow_contexts,
            )
            .await?;

            let mut item_switches = 0_usize;
            for (_owner, step_pkg, _) in &expanded {
                if let Some(prev) = prev_pkg.as_deref()
                    && prev != step_pkg
                {
                    item_switches += 1;
                }
                prev_pkg = Some(step_pkg.clone());
            }
            if expanded.is_empty() {
                if let Some(prev) = prev_pkg.as_deref()
                    && prev != flow.package_name
                {
                    item_switches += 1;
                }
                prev_pkg = Some(flow.package_name.clone());
            }
            app_switches += item_switches;
            total_steps += expanded.len();

            let requires_app_switch = idx == 0 || item_switches > 0;
            child_flows.push(ComposeChildPlan {
                order: idx + 1,
                flow_id: flow.id,
                flow_name: flow.name,
                package_name: flow.package_name,
                requires_app_switch,
                step_count: expanded.len(),
                validated_inputs: validated,
            });
        }

        Ok((
            ComposeRunPlan {
                run_id,
                device_id: req.device_id.clone(),
                child_flows,
                total_steps,
                app_switches,
            },
            flow_contexts,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_and_validate_child_flows<'a>(
        &'a self,
        flow: &'a SavedFlow,
        merged_inputs: &'a Value,
        active_branches: Option<&'a [String]>,
        out: &'a mut Vec<(String, String, FlowStep)>,
        visited: &'a mut HashSet<String>,
        contexts: &'a mut HashMap<String, (Value, Vec<String>)>,
    ) -> BoxFuture<'a, Result<(), FlowError>> {
        Box::pin(async move {
            for step in &flow.steps {
                if let Some(child_id) = step.child_flow_id.as_deref() {
                    if !visited.insert(child_id.to_owned()) {
                        return Err(FlowError::Validation(format!(
                            "cycle detected in child_flow_id '{child_id}'"
                        )));
                    }
                    let child = self.get_flow(child_id).await?;
                    let validated = validate_flow_inputs(&child, merged_inputs, active_branches)?;
                    let secrets = collect_flow_secrets(&child, &validated);
                    contexts.insert(child.id.clone(), (validated, secrets));
                    self.expand_and_validate_child_flows(
                        &child,
                        merged_inputs,
                        active_branches,
                        out,
                        visited,
                        contexts,
                    )
                    .await?;
                    visited.remove(child_id);
                } else {
                    out.push((flow.id.clone(), flow.package_name.clone(), step.clone()));
                }
            }
            Ok(())
        })
    }

    pub async fn execute_single_action(
        &self,
        device_id: &str,
        req: &SingleActionRequest,
        driver: &dyn DeviceDriver,
    ) -> Result<(RecordObservationResult, ExecutedStepOutcome), FlowError> {
        if device_id.trim().is_empty() {
            return Err(FlowError::Validation("device_id is required".to_owned()));
        }
        if req.package_name.trim().is_empty() {
            return Err(FlowError::Validation("package_name is required".to_owned()));
        }

        let from_screen_id = if let Some(id) = req.from_screen_id.clone() {
            Some(id)
        } else if let Some(snap) = &req.from_screen {
            let rec = self
                .recording
                .upsert_screen(snap, req.user_uuid_id.as_deref(), Utc::now())
                .await?;
            Some(rec.id)
        } else {
            None
        };

        let expected_screen = if let Some(exp_id) = req.expected_screen_id.as_deref() {
            self.recording.get_screen(exp_id).await?
        } else if let Some(exp_snap) = &req.expected_screen {
            Some(
                self.recording
                    .upsert_screen(exp_snap, req.user_uuid_id.as_deref(), Utc::now())
                    .await?,
            )
        } else {
            None
        };

        let ack = driver
            .execute_action(
                device_id,
                &req.package_name,
                &req.action_type,
                &req.selector,
                &req.params,
            )
            .await;

        let (
            outcome_kind,
            to_snap,
            to_screen_id,
            duration_ms,
            wait_elapsed_ms,
            recovery_ms,
            err_msg,
        ) = match ack {
            Err(err) => (
                ActionOutcomeKind::Unknown,
                None,
                None,
                1_i64,
                0_i64,
                req.recovery_ms,
                Some(err.to_string()),
            ),
            Ok(ack) if browser_gate(device_id, &ack).is_some() => (
                ActionOutcomeKind::Unknown,
                ack.immediate_screen.clone(),
                None,
                ack.duration_ms,
                0,
                0,
                browser_gate(device_id, &ack),
            ),
            Ok(ack) => {
                let observed_snap = req.observed_screen.clone().or(ack.immediate_screen);
                if let Some(ref exp_screen) = expected_screen {
                    if let Some(ref obs_snap) = observed_snap {
                        if match_screen(obs_snap, std::slice::from_ref(exp_screen)).is_some() {
                            (
                                ActionOutcomeKind::ConfirmedArrival,
                                Some(obs_snap.clone()),
                                None,
                                ack.duration_ms,
                                0_i64,
                                0_i64,
                                None,
                            )
                        } else {
                            (
                                ActionOutcomeKind::WrongScreen,
                                Some(obs_snap.clone()),
                                None,
                                ack.duration_ms,
                                0_i64,
                                req.recovery_ms.max(ack.recovery_ms),
                                Some("observed screen did not match expected screen".to_owned()),
                            )
                        }
                    } else if let Some(ref obs_id) = req.observed_screen_id {
                        if obs_id == &exp_screen.id {
                            (
                                ActionOutcomeKind::ConfirmedArrival,
                                None,
                                Some(obs_id.clone()),
                                ack.duration_ms,
                                0_i64,
                                0_i64,
                                None,
                            )
                        } else {
                            (
                                ActionOutcomeKind::WrongScreen,
                                None,
                                Some(obs_id.clone()),
                                ack.duration_ms,
                                0_i64,
                                req.recovery_ms.max(ack.recovery_ms),
                                Some("observed screen id did not match expected screen".to_owned()),
                            )
                        }
                    } else {
                        let wait_res = wait_for_expected_screen(
                            driver,
                            device_id,
                            &req.package_name,
                            exp_screen,
                            req.timeout_ms.max(10) as u64,
                            10,
                        )
                        .await;
                        match wait_res {
                            WaitScreenOutcome::Matched {
                                snapshot,
                                elapsed_ms,
                                ..
                            } => (
                                ActionOutcomeKind::ConfirmedArrival,
                                Some(snapshot),
                                None,
                                ack.duration_ms + elapsed_ms,
                                elapsed_ms,
                                0_i64,
                                None,
                            ),
                            WaitScreenOutcome::WrongScreen {
                                snapshot,
                                elapsed_ms,
                                ..
                            } => (
                                ActionOutcomeKind::WrongScreen,
                                Some(snapshot),
                                None,
                                ack.duration_ms + elapsed_ms,
                                elapsed_ms,
                                req.recovery_ms.max(ack.recovery_ms),
                                Some("bounded wait ended on wrong screen".to_owned()),
                            ),
                            WaitScreenOutcome::Timeout { elapsed_ms, .. } => (
                                ActionOutcomeKind::Unknown,
                                None,
                                None,
                                ack.duration_ms + elapsed_ms,
                                elapsed_ms,
                                req.recovery_ms.max(ack.recovery_ms),
                                Some("timed out waiting for expected screen".to_owned()),
                            ),
                        }
                    }
                } else if let Some(obs_snap) = observed_snap {
                    let (_, _) = compute_screen_fingerprint(&obs_snap);
                    (
                        ActionOutcomeKind::CommandSent,
                        Some(obs_snap),
                        None,
                        ack.duration_ms,
                        0_i64,
                        0_i64,
                        None,
                    )
                } else {
                    (
                        ActionOutcomeKind::CommandSent,
                        None,
                        req.observed_screen_id.clone(),
                        ack.duration_ms,
                        0_i64,
                        0_i64,
                        None,
                    )
                }
            }
        };

        let obs_res = self
            .recording
            .record_observation(&ScreenObservation {
                id: None,
                user_uuid_id: req.user_uuid_id.clone(),
                run_id: req.run_id.clone(),
                device_id: Some(device_id.to_owned()),
                package_name: req.package_name.clone(),
                app_version: req.app_version.clone(),
                android_version: req.android_version.clone(),
                from_screen: None,
                from_screen_id,
                to_screen: to_snap,
                to_screen_id,
                expected_screen_id: expected_screen.as_ref().map(|s| s.id.clone()),
                transition_id: None,
                action_type: req.action_type.clone(),
                selector: req.selector.clone(),
                action_payload: if is_browser(device_id) {
                    json!({})
                } else {
                    req.params.clone()
                },
                outcome_kind,
                duration_ms,
                recovery_ms,
                repeatable: req.repeatable,
                is_dangerous: req.is_dangerous,
                is_relaunch: req.action_type == "launch_app",
                context: json!({ "single_action": true }),
                observed_at: Some(Utc::now()),
            })
            .await?;

        let status = match outcome_kind {
            ActionOutcomeKind::ConfirmedArrival | ActionOutcomeKind::CommandSent => "completed",
            ActionOutcomeKind::WrongScreen | ActionOutcomeKind::Unknown => "failed",
        }
        .to_owned();

        let step_outcome = ExecutedStepOutcome {
            step_order: 1,
            child_flow_id: None,
            package_name: req.package_name.clone(),
            step_name: req.action_type.clone(),
            action_type: req.action_type.clone(),
            status,
            outcome_kind,
            screen_id: obs_res.to_screen.as_ref().map(|s| s.id.clone()),
            duration_ms,
            wait_elapsed_ms,
            observation_id: Some(obs_res.observation.id.clone()),
            error_code: err_msg.as_ref().map(|message| {
                if is_browser(device_id) && message.starts_with("waiting_for_") {
                    message.clone()
                } else {
                    outcome_kind.as_str().to_owned()
                }
            }),
            error_message: err_msg,
        };

        Ok((obs_res, step_outcome))
    }

    pub async fn execute_flow(
        &self,
        flow_id: &str,
        req: &ExecuteFlowRequest,
        driver: &dyn DeviceDriver,
    ) -> Result<SingleRequestExecutionResult, FlowError> {
        let compose_req = ComposeRunRequest {
            device_id: req.device_id.clone(),
            run_id: req.run_id.clone(),
            user_uuid_id: req.user_uuid_id.clone(),
            flows: vec![crate::domain::models::ComposeFlowItem {
                flow_id: flow_id.to_owned(),
                inputs: req.inputs.clone(),
                active_branches: req.active_branches.clone(),
            }],
            shared_inputs: json!({}),
            stop_on_failure: true,
            app_version: req.app_version.clone(),
            android_version: req.android_version.clone(),
            step_simulations: req.step_simulations.clone(),
        };
        self.execute_composed_flows(&compose_req, driver).await
    }

    pub async fn execute_composed_flows(
        &self,
        req: &ComposeRunRequest,
        driver: &dyn DeviceDriver,
    ) -> Result<SingleRequestExecutionResult, FlowError> {
        let (plan, flow_contexts) = self.build_composed_execution_plan(req).await?;
        let primary_flow_id = plan.child_flows.first().map(|c| c.flow_id.as_str());
        let now = Utc::now();

        let mut all_secrets: Vec<String> = Vec::new();
        for (_, secrets) in flow_contexts.values() {
            all_secrets.extend(secrets.iter().cloned());
        }

        self.insert_run_record(
            &plan.run_id,
            req.user_uuid_id.as_deref(),
            primary_flow_id,
            Some(&req.device_id),
            None,
            None,
            now,
        )
        .await?;

        let mut completed_steps: Vec<ExecutedStepOutcome> = Vec::new();
        let mut failed_step: Option<ExecutedStepOutcome> = None;
        let mut current_app_package: Option<String> = None;
        let mut current_child_flow_id: Option<String> = None;
        let mut current_step_order: Option<i32> = None;
        let mut total_duration_ms = 0_i64;
        let mut global_step_order = 0_i32;

        'outer: for child in &plan.child_flows {
            let flow = self.get_flow(&child.flow_id).await?;
            current_child_flow_id = Some(flow.id.clone());

            let mut visited_child_flows = HashSet::new();
            visited_child_flows.insert(flow.id.clone());

            let mut expanded_steps: Vec<(String, String, FlowStep)> = Vec::new();
            self.expand_flow_steps(&flow, &mut expanded_steps, &mut visited_child_flows)
                .await?;

            if expanded_steps.is_empty() {
                if let Err(fail) = self
                    .verify_or_switch_app(
                        driver,
                        &req.device_id,
                        &flow.package_name,
                        &flow.id,
                        &mut global_step_order,
                        &mut current_step_order,
                    )
                    .await
                {
                    self.record_run_step(&plan.run_id, None, &fail, &all_secrets, Utc::now())
                        .await?;
                    failed_step = Some(fail);
                    break 'outer;
                }
                current_app_package = Some(flow.package_name.clone());
                continue;
            }

            for (owner_flow_id, pkg, step) in expanded_steps {
                // An external redirect may be the intended destination of this step.
                // The browser verifies its expected origin under the action lock.
                if !(is_browser(&req.device_id)
                    && (step.action_type == "navigate"
                        || step.params.get("expected_origin").is_some()))
                    && current_app_package.as_deref() != Some(pkg.as_str())
                    && let Err(fail) = self
                        .verify_or_switch_app(
                            driver,
                            &req.device_id,
                            &pkg,
                            &owner_flow_id,
                            &mut global_step_order,
                            &mut current_step_order,
                        )
                        .await
                {
                    self.record_run_step(&plan.run_id, None, &fail, &all_secrets, Utc::now())
                        .await?;
                    failed_step = Some(fail);
                    break 'outer;
                }

                global_step_order += 1;
                current_step_order = Some(global_step_order);
                current_child_flow_id = Some(owner_flow_id.clone());
                current_app_package = Some(pkg.clone());

                self.update_run_progress(
                    &plan.run_id,
                    current_app_package.as_deref(),
                    current_child_flow_id.as_deref(),
                    current_step_order,
                    Utc::now(),
                )
                .await?;

                let (owner_inputs, owner_secrets) = flow_contexts
                    .get(&owner_flow_id)
                    .map(|(v, s)| (v, s.as_slice()))
                    .unwrap_or((&child.validated_inputs, &[]));

                let resolved_selector = substitute_value(&step.selector, owner_inputs);
                let resolved_params = substitute_value(&step.params, owner_inputs);

                let expected_screen = if let Some(exp_id) = step.expected_screen_id.as_deref() {
                    self.recording.get_screen(exp_id).await?
                } else {
                    None
                };

                let ack = driver
                    .execute_action(
                        &req.device_id,
                        &pkg,
                        &step.action_type,
                        &resolved_selector,
                        &resolved_params,
                    )
                    .await;

                let (
                    outcome_kind,
                    to_snap,
                    duration_ms,
                    wait_elapsed_ms,
                    recovery_ms,
                    err_code,
                    err_msg,
                ) = match ack {
                    Err(err) => (
                        ActionOutcomeKind::Unknown,
                        None,
                        1_i64,
                        0_i64,
                        0_i64,
                        Some("driver_command_failed".to_owned()),
                        Some(err.to_string()),
                    ),
                    Ok(ack) if browser_gate(&req.device_id, &ack).is_some() => (
                        ActionOutcomeKind::Unknown,
                        ack.immediate_screen.clone(),
                        ack.duration_ms,
                        0,
                        0,
                        browser_gate(&req.device_id, &ack),
                        Some("Manual intervention required in the browser.".to_owned()),
                    ),
                    Ok(ack) => {
                        if let Some(ref exp_screen) = expected_screen {
                            if let Some(ref snap) = ack.immediate_screen {
                                if match_screen(snap, std::slice::from_ref(exp_screen)).is_some() {
                                    (
                                        ActionOutcomeKind::ConfirmedArrival,
                                        Some(snap.clone()),
                                        ack.duration_ms,
                                        0_i64,
                                        0_i64,
                                        None,
                                        None,
                                    )
                                } else {
                                    (
                                        ActionOutcomeKind::WrongScreen,
                                        Some(snap.clone()),
                                        ack.duration_ms,
                                        0_i64,
                                        ack.recovery_ms,
                                        Some("wrong_screen".to_owned()),
                                        Some("step arrived on unexpected screen".to_owned()),
                                    )
                                }
                            } else {
                                let wait_res = wait_for_expected_screen(
                                    driver,
                                    &req.device_id,
                                    &pkg,
                                    exp_screen,
                                    step.timeout_ms.max(10) as u64,
                                    10,
                                )
                                .await;
                                match wait_res {
                                    WaitScreenOutcome::Matched {
                                        snapshot,
                                        elapsed_ms,
                                        ..
                                    } => (
                                        ActionOutcomeKind::ConfirmedArrival,
                                        Some(snapshot),
                                        ack.duration_ms + elapsed_ms,
                                        elapsed_ms,
                                        0_i64,
                                        None,
                                        None,
                                    ),
                                    WaitScreenOutcome::WrongScreen {
                                        snapshot,
                                        elapsed_ms,
                                        ..
                                    } => (
                                        ActionOutcomeKind::WrongScreen,
                                        Some(snapshot),
                                        ack.duration_ms + elapsed_ms,
                                        elapsed_ms,
                                        ack.recovery_ms,
                                        Some("wrong_screen".to_owned()),
                                        Some("bounded wait ended on wrong screen".to_owned()),
                                    ),
                                    WaitScreenOutcome::Timeout { elapsed_ms, .. } => (
                                        ActionOutcomeKind::Unknown,
                                        None,
                                        ack.duration_ms + elapsed_ms,
                                        elapsed_ms,
                                        ack.recovery_ms,
                                        Some("expected_screen_timeout".to_owned()),
                                        Some("timed out waiting for expected screen".to_owned()),
                                    ),
                                }
                            }
                        } else {
                            (
                                ActionOutcomeKind::CommandSent,
                                ack.immediate_screen,
                                ack.duration_ms,
                                0_i64,
                                0_i64,
                                None,
                                None,
                            )
                        }
                    }
                };

                total_duration_ms += duration_ms;

                let obs_res = self
                    .recording
                    .record_observation_with_secrets(
                        &ScreenObservation {
                            id: None,
                            user_uuid_id: req.user_uuid_id.clone(),
                            run_id: Some(plan.run_id.clone()),
                            device_id: Some(req.device_id.clone()),
                            package_name: pkg.clone(),
                            app_version: req.app_version.clone(),
                            android_version: req.android_version.clone(),
                            from_screen: None,
                            from_screen_id: None,
                            to_screen: to_snap,
                            to_screen_id: None,
                            expected_screen_id: step.expected_screen_id.clone(),
                            transition_id: None,
                            action_type: step.action_type.clone(),
                            selector: resolved_selector,
                            action_payload: if is_browser(&req.device_id) {
                                json!({})
                            } else {
                                resolved_params
                            },
                            outcome_kind,
                            duration_ms,
                            recovery_ms,
                            repeatable: step.repeatable,
                            is_dangerous: step.is_dangerous,
                            is_relaunch: step.action_type == "launch_app",
                            context: json!({
                                "flow_id": owner_flow_id,
                                "step_name": step.name,
                            }),
                            observed_at: Some(Utc::now()),
                        },
                        owner_secrets,
                    )
                    .await?;

                let step_failed = matches!(
                    outcome_kind,
                    ActionOutcomeKind::WrongScreen | ActionOutcomeKind::Unknown
                );

                let outcome = ExecutedStepOutcome {
                    step_order: global_step_order,
                    child_flow_id: Some(owner_flow_id),
                    package_name: pkg,
                    step_name: step.name.clone(),
                    action_type: step.action_type.clone(),
                    status: if step_failed {
                        "failed".to_owned()
                    } else {
                        "completed".to_owned()
                    },
                    outcome_kind,
                    screen_id: obs_res.to_screen.as_ref().map(|s| s.id.clone()),
                    duration_ms,
                    wait_elapsed_ms,
                    observation_id: Some(obs_res.observation.id),
                    error_code: err_code,
                    error_message: err_msg,
                };

                self.record_run_step(
                    &plan.run_id,
                    Some(&step.id),
                    &outcome,
                    owner_secrets,
                    Utc::now(),
                )
                .await?;

                if step_failed {
                    let gate = outcome
                        .error_code
                        .as_deref()
                        .is_some_and(|code| code.starts_with("waiting_for_"));
                    failed_step = Some(outcome);
                    if req.stop_on_failure || gate {
                        break 'outer;
                    }
                } else {
                    completed_steps.push(outcome);
                }
            }
        }

        let final_status = match (&failed_step, completed_steps.is_empty()) {
            (None, _) => "completed",
            (Some(_), false) => "partial_failure",
            (Some(_), true) => "failed",
        }
        .to_owned();

        let result = SingleRequestExecutionResult {
            run_id: plan.run_id.clone(),
            device_id: req.device_id.clone(),
            status: final_status.clone(),
            planner_version: None,
            scorer_version: None,
            current_app_package,
            current_child_flow_id,
            current_step_order,
            completed_steps,
            failed_step: failed_step.clone(),
            total_duration_ms,
            error_code: failed_step.as_ref().and_then(|f| f.error_code.clone()),
            error_message: failed_step.as_ref().and_then(|f| f.error_message.clone()),
        };

        self.finalize_run_record(&plan.run_id, &result, &all_secrets, Utc::now())
            .await?;

        Ok(result)
    }

    async fn verify_or_switch_app(
        &self,
        driver: &dyn DeviceDriver,
        device_id: &str,
        target_package: &str,
        flow_id: &str,
        global_step_order: &mut i32,
        current_step_order: &mut Option<i32>,
    ) -> Result<(), ExecutedStepOutcome> {
        let active_pkg = driver.current_app_package(device_id).await.unwrap_or(None);
        if active_pkg.as_deref() == Some(target_package) {
            return Ok(());
        }

        let _ = driver.launch_app(device_id, target_package).await;
        let verified_pkg = driver.current_app_package(device_id).await.unwrap_or(None);
        if verified_pkg.as_deref() == Some(target_package) {
            return Ok(());
        }

        let msg = format!(
            "failed to verify target app '{target_package}' opened before running child flow '{flow_id}' (active={verified_pkg:?})"
        );
        *global_step_order += 1;
        *current_step_order = Some(*global_step_order);
        Err(ExecutedStepOutcome {
            step_order: *global_step_order,
            child_flow_id: Some(flow_id.to_owned()),
            package_name: target_package.to_owned(),
            step_name: format!("switch_to_{target_package}"),
            action_type: "launch_app".to_owned(),
            status: "failed".to_owned(),
            outcome_kind: ActionOutcomeKind::WrongScreen,
            screen_id: None,
            duration_ms: 0,
            wait_elapsed_ms: 0,
            observation_id: None,
            error_code: Some("app_switch_verification_failed".to_owned()),
            error_message: Some(msg),
        })
    }

    fn expand_flow_steps<'a>(
        &'a self,
        flow: &'a SavedFlow,
        out: &'a mut Vec<(String, String, FlowStep)>,
        visited: &'a mut HashSet<String>,
    ) -> BoxFuture<'a, Result<(), FlowError>> {
        Box::pin(async move {
            for step in &flow.steps {
                if let Some(child_id) = step.child_flow_id.as_deref() {
                    if !visited.insert(child_id.to_owned()) {
                        return Err(FlowError::Validation(format!(
                            "cycle detected in child_flow_id '{child_id}'"
                        )));
                    }
                    let child = self.get_flow(child_id).await?;
                    self.expand_flow_steps(&child, out, visited).await?;
                    visited.remove(child_id);
                } else {
                    out.push((flow.id.clone(), flow.package_name.clone(), step.clone()));
                }
            }
            Ok(())
        })
    }

    pub async fn navigate_route(
        &self,
        req: &NavigateRouteRequest,
        driver: &dyn DeviceDriver,
    ) -> Result<SingleRequestExecutionResult, FlowError> {
        const MAX_REPLANS: usize = 3;
        const MAX_RETRY_ATTEMPTS: usize = 3;

        if req.device_id.trim().is_empty() {
            return Err(FlowError::Validation("device_id is required".to_owned()));
        }

        let plan = self.plan_route(&req.plan_request).await?;
        let run_id = req
            .run_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let now = Utc::now();

        self.insert_run_record(
            &run_id,
            req.user_uuid_id.as_deref(),
            None,
            Some(&req.device_id),
            Some(&plan.planner_version),
            Some(&plan.scorer_version),
            now,
        )
        .await?;

        let mut completed_steps = Vec::new();
        let mut failed_step: Option<ExecutedStepOutcome> = None;
        let mut total_duration_ms = 0_i64;
        let mut current_step_order = None;
        let mut step_order_counter = 0_i32;
        let mut replans_used = 0_usize;
        let mut remaining_steps: VecDeque<PlannedStep> = plan.selected_steps.into_iter().collect();

        'route_loop: while let Some(step) = remaining_steps.pop_front() {
            let max_attempts = if step.auto_retry_allowed {
                MAX_RETRY_ATTEMPTS
            } else {
                1
            };

            let expected_screen = self.recording.get_screen(&step.to_screen_id).await?;
            let timeout = req.timeout_ms_per_step.unwrap_or(10_000).max(10) as u64;

            for attempt in 1..=max_attempts {
                step_order_counter += 1;
                current_step_order = Some(step_order_counter);

                self.update_run_progress(
                    &run_id,
                    Some(&plan.package_name),
                    None,
                    current_step_order,
                    Utc::now(),
                )
                .await?;

                let ack = driver
                    .execute_action(
                        &req.device_id,
                        &plan.package_name,
                        &step.action_type,
                        &step.selector,
                        &json!({}),
                    )
                    .await;

                let (
                    outcome_kind,
                    to_snap,
                    duration_ms,
                    wait_elapsed_ms,
                    recovery_ms,
                    err_code,
                    err_msg,
                ) = match ack {
                    Err(err) => (
                        ActionOutcomeKind::Unknown,
                        None,
                        1_i64,
                        0_i64,
                        0_i64,
                        Some("driver_command_failed".to_owned()),
                        Some(err.to_string()),
                    ),
                    Ok(ack) if browser_gate(&req.device_id, &ack).is_some() => (
                        ActionOutcomeKind::Unknown,
                        ack.immediate_screen.clone(),
                        ack.duration_ms,
                        0,
                        0,
                        browser_gate(&req.device_id, &ack),
                        Some("Manual intervention required in the browser.".to_owned()),
                    ),
                    Ok(ack) => {
                        if let Some(ref exp_screen) = expected_screen {
                            if let Some(ref snap) = ack.immediate_screen {
                                if match_screen(snap, std::slice::from_ref(exp_screen)).is_some() {
                                    (
                                        ActionOutcomeKind::ConfirmedArrival,
                                        Some(snap.clone()),
                                        ack.duration_ms,
                                        0_i64,
                                        0_i64,
                                        None,
                                        None,
                                    )
                                } else {
                                    (
                                        ActionOutcomeKind::WrongScreen,
                                        Some(snap.clone()),
                                        ack.duration_ms,
                                        0_i64,
                                        ack.recovery_ms,
                                        Some("wrong_screen".to_owned()),
                                        Some("navigation step arrived on wrong screen".to_owned()),
                                    )
                                }
                            } else {
                                match wait_for_expected_screen(
                                    driver,
                                    &req.device_id,
                                    &plan.package_name,
                                    exp_screen,
                                    timeout,
                                    10,
                                )
                                .await
                                {
                                    WaitScreenOutcome::Matched {
                                        snapshot,
                                        elapsed_ms,
                                        ..
                                    } => (
                                        ActionOutcomeKind::ConfirmedArrival,
                                        Some(snapshot),
                                        ack.duration_ms + elapsed_ms,
                                        elapsed_ms,
                                        0_i64,
                                        None,
                                        None,
                                    ),
                                    WaitScreenOutcome::WrongScreen {
                                        snapshot,
                                        elapsed_ms,
                                        ..
                                    } => (
                                        ActionOutcomeKind::WrongScreen,
                                        Some(snapshot),
                                        ack.duration_ms + elapsed_ms,
                                        elapsed_ms,
                                        ack.recovery_ms,
                                        Some("wrong_screen".to_owned()),
                                        Some("bounded wait ended on wrong screen".to_owned()),
                                    ),
                                    WaitScreenOutcome::Timeout { elapsed_ms, .. } => (
                                        ActionOutcomeKind::Unknown,
                                        None,
                                        ack.duration_ms + elapsed_ms,
                                        elapsed_ms,
                                        ack.recovery_ms,
                                        Some("expected_screen_timeout".to_owned()),
                                        Some("timed out waiting for expected screen".to_owned()),
                                    ),
                                }
                            }
                        } else {
                            (
                                ActionOutcomeKind::CommandSent,
                                ack.immediate_screen,
                                ack.duration_ms,
                                0_i64,
                                0_i64,
                                None,
                                None,
                            )
                        }
                    }
                };

                total_duration_ms += duration_ms;

                let obs_res = self
                    .recording
                    .record_observation(&ScreenObservation {
                        id: None,
                        user_uuid_id: req.user_uuid_id.clone(),
                        run_id: Some(run_id.clone()),
                        device_id: Some(req.device_id.clone()),
                        package_name: plan.package_name.clone(),
                        app_version: req.plan_request.app_version.clone(),
                        android_version: req.plan_request.android_version.clone(),
                        from_screen: None,
                        from_screen_id: Some(step.from_screen_id.clone()),
                        to_screen: to_snap,
                        to_screen_id: None,
                        expected_screen_id: Some(step.to_screen_id.clone()),
                        transition_id: if step.transition_id.starts_with("relaunch:") {
                            None
                        } else {
                            Some(step.transition_id.clone())
                        },
                        action_type: step.action_type.clone(),
                        selector: step.selector.clone(),
                        action_payload: json!({}),
                        outcome_kind,
                        duration_ms,
                        recovery_ms,
                        repeatable: step.repeatable,
                        is_dangerous: step.is_dangerous,
                        is_relaunch: step.is_relaunch,
                        context: json!({
                            "planner_version": plan.planner_version,
                            "scorer_version": plan.scorer_version,
                            "attempt": attempt,
                            "replans_used": replans_used,
                        }),
                        observed_at: Some(Utc::now()),
                    })
                    .await?;

                let failed = matches!(
                    outcome_kind,
                    ActionOutcomeKind::WrongScreen | ActionOutcomeKind::Unknown
                );

                let outcome = ExecutedStepOutcome {
                    step_order: step_order_counter,
                    child_flow_id: None,
                    package_name: plan.package_name.clone(),
                    step_name: step.transition_id.clone(),
                    action_type: step.action_type.clone(),
                    status: if failed {
                        "failed".to_owned()
                    } else {
                        "completed".to_owned()
                    },
                    outcome_kind,
                    screen_id: obs_res.to_screen.as_ref().map(|s| s.id.clone()),
                    duration_ms,
                    wait_elapsed_ms,
                    observation_id: Some(obs_res.observation.id),
                    error_code: err_code,
                    error_message: err_msg,
                };

                self.record_run_step(&run_id, None, &outcome, &[], Utc::now())
                    .await?;

                if !failed {
                    completed_steps.push(outcome);
                    continue 'route_loop;
                }

                if outcome_kind == ActionOutcomeKind::WrongScreen
                    && replans_used < MAX_REPLANS
                    && let Some(ref observed_id) = outcome.screen_id
                {
                    if observed_id == &req.plan_request.destination_screen_id {
                        completed_steps.push(outcome);
                        break 'route_loop;
                    }
                    let mut replan_req = req.plan_request.clone();
                    replan_req.current_screen_id = observed_id.clone();
                    if let Ok(new_plan) = self.plan_route(&replan_req).await {
                        replans_used += 1;
                        remaining_steps = new_plan.selected_steps.into_iter().collect();
                        continue 'route_loop;
                    }
                }

                if attempt < max_attempts
                    && !outcome
                        .error_code
                        .as_deref()
                        .is_some_and(|code| code.starts_with("waiting_for_"))
                {
                    continue;
                }

                failed_step = Some(outcome);
                break 'route_loop;
            }
        }

        let final_status = match (&failed_step, completed_steps.is_empty()) {
            (None, _) => "completed",
            (Some(_), false) => "partial_failure",
            (Some(_), true) => "failed",
        }
        .to_owned();

        let result = SingleRequestExecutionResult {
            run_id: run_id.clone(),
            device_id: req.device_id.clone(),
            status: final_status,
            planner_version: Some(plan.planner_version),
            scorer_version: Some(plan.scorer_version),
            current_app_package: Some(plan.package_name),
            current_child_flow_id: None,
            current_step_order,
            completed_steps,
            failed_step: failed_step.clone(),
            total_duration_ms,
            error_code: failed_step.as_ref().and_then(|f| f.error_code.clone()),
            error_message: failed_step.as_ref().and_then(|f| f.error_message.clone()),
        };

        self.finalize_run_record(&run_id, &result, &[], Utc::now())
            .await?;

        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_run_record(
        &self,
        run_id: &str,
        user_uuid_id: Option<&str>,
        flow_id: Option<&str>,
        device_id: Option<&str>,
        planner_version: Option<&str>,
        scorer_version: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(), FlowError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = now.to_rfc3339_opts(SecondsFormat::Millis, true);
                sqlx::query(
                    r#"
                    INSERT INTO runs (
                        id, user_uuid_id, flow_id, device_id, status, trigger_source,
                        planner_version, scorer_version, started_at, heartbeat_at, created_at, updated_at
                    ) VALUES (?, ?, ?, ?, 'running', 'api', ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(run_id)
                .bind(user_uuid_id)
                .bind(flow_id)
                .bind(device_id)
                .bind(planner_version)
                .bind(scorer_version)
                .bind(&ts)
                .bind(&ts)
                .bind(&ts)
                .bind(&ts)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    INSERT INTO runs (
                        id, user_uuid_id, flow_id, device_id, status, trigger_source,
                        planner_version, scorer_version, started_at, heartbeat_at, created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, 'running', 'api', $5, $6, $7, $8, $9, $10)
                    "#,
                )
                .bind(run_id)
                .bind(user_uuid_id)
                .bind(flow_id)
                .bind(device_id)
                .bind(planner_version)
                .bind(scorer_version)
                .bind(now)
                .bind(now)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    async fn update_run_progress(
        &self,
        run_id: &str,
        current_app_package: Option<&str>,
        current_child_flow_id: Option<&str>,
        current_step_order: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<(), FlowError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = now.to_rfc3339_opts(SecondsFormat::Millis, true);
                sqlx::query(
                    r#"
                    UPDATE runs
                    SET current_app = ?, current_child_flow_id = ?,
                        current_step_order = ?, heartbeat_at = ?, updated_at = ?
                    WHERE id = ?
                    "#,
                )
                .bind(current_app_package)
                .bind(current_child_flow_id)
                .bind(current_step_order.map(|v| v as i64))
                .bind(&ts)
                .bind(&ts)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    UPDATE runs
                    SET current_app = $1, current_child_flow_id = $2,
                        current_step_order = $3, heartbeat_at = $4, updated_at = $5
                    WHERE id = $6
                    "#,
                )
                .bind(current_app_package)
                .bind(current_child_flow_id)
                .bind(current_step_order)
                .bind(now)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    async fn record_run_step(
        &self,
        run_id: &str,
        flow_step_id: Option<&str>,
        outcome: &ExecutedStepOutcome,
        secrets: &[String],
        now: DateTime<Utc>,
    ) -> Result<(), FlowError> {
        let step_id = Uuid::new_v4().to_string();
        let extra = if secrets.is_empty() {
            None
        } else {
            Some(Redactor::from_secrets(secrets.to_vec()))
        };
        let output = redact_json_value(
            &serde_json::to_value(outcome).unwrap_or_else(|_| json!({})),
            &self.redactor,
            extra.as_ref(),
        );

        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = now.to_rfc3339();
                let out_str = serde_json::to_string(&output)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    INSERT INTO run_steps (
                        id, run_id, flow_step_id, child_flow_id, app_package,
                        step_order, step_name, status, attempt, screen_id,
                        output_json, error_code, error_message, started_at, finished_at,
                        created_at, updated_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(&step_id)
                .bind(run_id)
                .bind(flow_step_id)
                .bind(&outcome.child_flow_id)
                .bind(&outcome.package_name)
                .bind(outcome.step_order as i64)
                .bind(&outcome.step_name)
                .bind(&outcome.status)
                .bind(&outcome.screen_id)
                .bind(&out_str)
                .bind(&outcome.error_code)
                .bind(&outcome.error_message)
                .bind(&ts)
                .bind(&ts)
                .bind(&ts)
                .bind(&ts)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    INSERT INTO run_steps (
                        id, run_id, flow_step_id, child_flow_id, app_package,
                        step_order, step_name, status, attempt, screen_id,
                        output_json, error_code, error_message, started_at, finished_at,
                        created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 1, $9, $10, $11, $12, $13, $14, $15, $16)
                    "#,
                )
                .bind(&step_id)
                .bind(run_id)
                .bind(flow_step_id)
                .bind(&outcome.child_flow_id)
                .bind(&outcome.package_name)
                .bind(outcome.step_order)
                .bind(&outcome.step_name)
                .bind(&outcome.status)
                .bind(&outcome.screen_id)
                .bind(sqlx::types::Json(&output))
                .bind(&outcome.error_code)
                .bind(&outcome.error_message)
                .bind(now)
                .bind(now)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    async fn finalize_run_record(
        &self,
        run_id: &str,
        result: &SingleRequestExecutionResult,
        secrets: &[String],
        now: DateTime<Utc>,
    ) -> Result<(), FlowError> {
        let extra = if secrets.is_empty() {
            None
        } else {
            Some(Redactor::from_secrets(secrets.to_vec()))
        };
        let result_val = redact_json_value(
            &serde_json::to_value(result).unwrap_or_else(|_| json!({})),
            &self.redactor,
            extra.as_ref(),
        );

        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = now.to_rfc3339();
                let res_str = serde_json::to_string(&result_val)
                    .map_err(|e| FlowError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    UPDATE runs
                    SET status = ?, current_app = ?, current_child_flow_id = ?,
                        current_step_order = ?, result_json = ?, error_code = ?,
                        error_message = ?, finished_at = ?, updated_at = ?
                    WHERE id = ?
                    "#,
                )
                .bind(&result.status)
                .bind(&result.current_app_package)
                .bind(&result.current_child_flow_id)
                .bind(result.current_step_order.map(|v| v as i64))
                .bind(&res_str)
                .bind(&result.error_code)
                .bind(&result.error_message)
                .bind(&ts)
                .bind(&ts)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    UPDATE runs
                    SET status = $1, current_app = $2, current_child_flow_id = $3,
                        current_step_order = $4, result_json = $5, error_code = $6,
                        error_message = $7, finished_at = $8, updated_at = $9
                    WHERE id = $10
                    "#,
                )
                .bind(&result.status)
                .bind(&result.current_app_package)
                .bind(&result.current_child_flow_id)
                .bind(result.current_step_order)
                .bind(sqlx::types::Json(&result_val))
                .bind(&result.error_code)
                .bind(&result.error_message)
                .bind(now)
                .bind(now)
                .bind(run_id)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }
}

fn merge_json_objects(base: &Value, overlay: &Value) -> Value {
    let mut map = base.as_object().cloned().unwrap_or_default();
    if let Some(extra) = overlay.as_object() {
        for (k, v) in extra {
            map.insert(k.clone(), v.clone());
        }
    }
    Value::Object(map)
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>, FlowError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| FlowError::Database(format!("invalid timestamp '{raw}': {e}")))
}

fn parse_shared_step_sqlite(row: &sqlx::sqlite::SqliteRow) -> Result<SharedStep, FlowError> {
    let sel_str: String = row.try_get("selector_json")?;
    let params_str: String = row.try_get("params_json")?;
    let created: String = row.try_get("created_at")?;
    let updated: String = row.try_get("updated_at")?;
    Ok(SharedStep {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        slug: row.try_get("slug")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        package_name: row.try_get("package_name")?,
        action_type: row.try_get("action_type")?,
        selector: serde_json::from_str(&sel_str).unwrap_or_else(|_| json!({})),
        params: serde_json::from_str(&params_str).unwrap_or_else(|_| json!({})),
        is_dangerous: row.try_get::<i64, _>("is_dangerous")? != 0,
        created_at: parse_rfc3339(&created)?,
        updated_at: parse_rfc3339(&updated)?,
    })
}

fn parse_shared_step_pg(row: &sqlx::postgres::PgRow) -> Result<SharedStep, FlowError> {
    let sel_val: sqlx::types::Json<Value> = row.try_get("selector_json")?;
    let params_val: sqlx::types::Json<Value> = row.try_get("params_json")?;
    Ok(SharedStep {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        slug: row.try_get("slug")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        package_name: row.try_get("package_name")?,
        action_type: row.try_get("action_type")?,
        selector: sel_val.0,
        params: params_val.0,
        is_dangerous: row.try_get("is_dangerous")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn parse_flow_sqlite(row: &sqlx::sqlite::SqliteRow) -> Result<SavedFlow, FlowError> {
    let cfg_str: String = row.try_get("config_json")?;
    let created: String = row.try_get("created_at")?;
    let updated: String = row.try_get("updated_at")?;
    Ok(SavedFlow {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        slug: row.try_get("slug")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        package_name: row.try_get("package_name")?,
        version: row.try_get::<i64, _>("version")? as i32,
        is_active: row.try_get::<i64, _>("is_active")? != 0,
        allow_dangerous_actions: row.try_get::<i64, _>("allow_dangerous_actions")? != 0,
        config: serde_json::from_str(&cfg_str).unwrap_or_else(|_| json!({})),
        steps: Vec::new(),
        inputs: Vec::new(),
        created_at: parse_rfc3339(&created)?,
        updated_at: parse_rfc3339(&updated)?,
    })
}

fn parse_flow_pg(row: &sqlx::postgres::PgRow) -> Result<SavedFlow, FlowError> {
    let cfg_val: sqlx::types::Json<Value> = row.try_get("config_json")?;
    Ok(SavedFlow {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        slug: row.try_get("slug")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        package_name: row.try_get("package_name")?,
        version: row.try_get("version")?,
        is_active: row.try_get("is_active")?,
        allow_dangerous_actions: row.try_get("allow_dangerous_actions")?,
        config: cfg_val.0,
        steps: Vec::new(),
        inputs: Vec::new(),
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn parse_flow_step_sqlite(row: &sqlx::sqlite::SqliteRow) -> Result<FlowStep, FlowError> {
    let sel_str: String = row.try_get("selector_json")?;
    let params_str: String = row.try_get("params_json")?;
    let created: String = row.try_get("created_at")?;
    let updated: String = row.try_get("updated_at")?;
    Ok(FlowStep {
        id: row.try_get("id")?,
        flow_id: row.try_get("flow_id")?,
        step_order: row.try_get::<i64, _>("step_order")? as i32,
        name: row.try_get("name")?,
        shared_step_id: row.try_get("shared_step_id")?,
        child_flow_id: row.try_get("child_flow_id")?,
        action_type: row.try_get("action_type")?,
        selector: serde_json::from_str(&sel_str).unwrap_or_else(|_| json!({})),
        params: serde_json::from_str(&params_str).unwrap_or_else(|_| json!({})),
        expected_screen_id: row.try_get("expected_screen_id")?,
        timeout_ms: row.try_get::<i64, _>("timeout_ms")? as i32,
        max_retries: row.try_get::<i64, _>("max_retries")? as i32,
        is_dangerous: row.try_get::<i64, _>("is_dangerous")? != 0,
        repeatable: row.try_get::<i64, _>("repeatable")? != 0,
        created_at: parse_rfc3339(&created)?,
        updated_at: parse_rfc3339(&updated)?,
    })
}

fn parse_flow_step_pg(row: &sqlx::postgres::PgRow) -> Result<FlowStep, FlowError> {
    let sel_val: sqlx::types::Json<Value> = row.try_get("selector_json")?;
    let params_val: sqlx::types::Json<Value> = row.try_get("params_json")?;
    Ok(FlowStep {
        id: row.try_get("id")?,
        flow_id: row.try_get("flow_id")?,
        step_order: row.try_get("step_order")?,
        name: row.try_get("name")?,
        shared_step_id: row.try_get("shared_step_id")?,
        child_flow_id: row.try_get("child_flow_id")?,
        action_type: row.try_get("action_type")?,
        selector: sel_val.0,
        params: params_val.0,
        expected_screen_id: row.try_get("expected_screen_id")?,
        timeout_ms: row.try_get("timeout_ms")?,
        max_retries: row.try_get("max_retries")?,
        is_dangerous: row.try_get("is_dangerous")?,
        repeatable: row.try_get("repeatable")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn parse_flow_input_sqlite(row: &sqlx::sqlite::SqliteRow) -> Result<FlowInputSpec, FlowError> {
    let def_raw: Option<String> = row.try_get("default_value_json")?;
    let created: String = row.try_get("created_at")?;
    let updated: String = row.try_get("updated_at")?;
    Ok(FlowInputSpec {
        id: Some(row.try_get("id")?),
        flow_id: Some(row.try_get("flow_id")?),
        input_key: row.try_get("input_key")?,
        input_type: row.try_get("input_type")?,
        is_required: row.try_get::<i64, _>("is_required")? != 0,
        is_secret: row.try_get::<i64, _>("is_secret")? != 0,
        default_value: def_raw.and_then(|s| serde_json::from_str(&s).ok()),
        branch_name: row.try_get("branch_name")?,
        description: row.try_get("description")?,
        created_at: Some(parse_rfc3339(&created)?),
        updated_at: Some(parse_rfc3339(&updated)?),
    })
}

fn parse_flow_input_pg(row: &sqlx::postgres::PgRow) -> Result<FlowInputSpec, FlowError> {
    let def_val: Option<sqlx::types::Json<Value>> = row.try_get("default_value_json")?;
    Ok(FlowInputSpec {
        id: Some(row.try_get("id")?),
        flow_id: Some(row.try_get("flow_id")?),
        input_key: row.try_get("input_key")?,
        input_type: row.try_get("input_type")?,
        is_required: row.try_get("is_required")?,
        is_secret: row.try_get("is_secret")?,
        default_value: def_val.map(|v| v.0),
        branch_name: row.try_get("branch_name")?,
        description: row.try_get("description")?,
        created_at: Some(row.try_get("created_at")?),
        updated_at: Some(row.try_get("updated_at")?),
    })
}
