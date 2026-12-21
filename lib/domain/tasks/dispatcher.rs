use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::core::logs;
use crate::dal::local::adb::AdbAction;
use crate::dal::local::browser::BrowserError;
use crate::domain::models::device::{AllocationMode, IdentityStatus};
use crate::domain::models::flow::{
    ActionOutcomeKind, FlowStep, ScreenElement, ScreenObservation, ScreenSnapshot,
};
use crate::domain::models::queue::{
    CreateDecisionRequest, DecisionOption, ListDecisionsQuery, ListRunsQuery,
    RecordStepIntentRequest, RecordStepOutcomeRequest, Run, RunStatus, StepOutcomeKind,
};
use crate::domain::services::devices::{DeviceService, DeviceServiceError};
use crate::domain::services::devices::{browser_flow_params, is_browser};
use crate::domain::services::devices::{browser_origin, browser_replay_allowed};
use crate::domain::services::flows::FlowService;
use crate::domain::services::queue::{
    QueueError, QueueService, extract_xml_package_name, hierarchy_looks_like_sign_in,
};
use crate::domain::services::recording::{RecordingService, match_screen, parse_elements_from_xml};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct WorkerDevice {
    pub device_id: String,
    pub worker_id: String,
    pub group_ids: Vec<String>,
    pub allow_unpinned: bool,
}

impl WorkerDevice {
    pub fn new(
        device_id: impl Into<String>,
        worker_id: impl Into<String>,
        group_ids: Vec<String>,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            worker_id: worker_id.into(),
            group_ids,
            allow_unpinned: true,
        }
    }

    pub fn with_allow_unpinned(mut self, allow_unpinned: bool) -> Self {
        self.allow_unpinned = allow_unpinned;
        self
    }
}

#[derive(Debug, Clone)]
pub struct StepDescriptor {
    pub step_name: String,
    pub flow_step_id: Option<String>,
    pub intent: Value,
    pub repeatable: bool,
    pub current_app: Option<String>,
    pub current_child_flow_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StepExecutionRequest {
    pub run: Run,
    pub step_order: i64,
    pub step_name: String,
    pub flow_step_id: Option<String>,
    pub intent: Value,
    pub repeatable: bool,
    pub device_id: String,
}

#[derive(Debug, Clone)]
pub enum StepExecutionOutcome {
    Completed {
        output: Option<Value>,
        observed_screen: Option<Value>,
        screen_id: Option<String>,
        has_more_steps: bool,
        next_step_name: Option<String>,
        next_intent: Option<Value>,
        next_repeatable: bool,
        duration_ms: i64,
    },
    Failed {
        error_code: String,
        error_message: String,
        observed_screen: Option<Value>,
        duration_ms: i64,
    },
    UnknownOutcome {
        error_code: String,
        error_message: String,
        observed_screen: Option<Value>,
        duration_ms: i64,
    },
    Disconnected {
        reason: String,
        observed_screen: Option<Value>,
        duration_ms: i64,
    },
    SignInRequired {
        reason: String,
        observed_screen: Option<Value>,
        duration_ms: i64,
    },
    DecisionRequired {
        decision: CreateDecisionRequest,
        observed_screen: Option<Value>,
        duration_ms: i64,
    },
}

pub trait StepExecutor: Send + Sync {
    fn execute_step(&self, request: StepExecutionRequest) -> BoxFuture<'_, StepExecutionOutcome>;

    fn describe_step<'a>(
        &'a self,
        _run: &'a Run,
        _step_order: i64,
    ) -> BoxFuture<'a, Option<StepDescriptor>> {
        Box::pin(async { None })
    }
}

#[derive(Debug, Clone)]
pub struct DispatcherConfig {
    pub poll_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub max_steps_per_tick: usize,
    pub discovery_interval: Duration,
    pub auto_discover: bool,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            heartbeat_timeout: Duration::from_secs(60),
            max_steps_per_tick: 64,
            discovery_interval: Duration::from_secs(5),
            auto_discover: true,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DispatchTickResult {
    Idle,
    Completed(Run),
    Paused(Run),
    WaitingForSignIn(Run),
    WaitingForDecision(Run),
    PausedUnknownOutcome(Run),
    Disconnected(Run),
    Failed(Run),
    StoppedExternally(Run),
}

#[derive(Clone)]
pub struct QueueDispatcher {
    queue: QueueService,
    executor: Arc<dyn StepExecutor>,
    config: DispatcherConfig,
}

impl QueueDispatcher {
    pub fn new(
        queue: QueueService,
        executor: Arc<dyn StepExecutor>,
        config: DispatcherConfig,
    ) -> Self {
        Self {
            queue,
            executor,
            config,
        }
    }

    pub fn queue(&self) -> &QueueService {
        &self.queue
    }

    pub async fn recover_orphans(&self, now: DateTime<Utc>) -> Result<Vec<String>, QueueError> {
        let timeout_secs = self.config.heartbeat_timeout.as_secs().max(1) as i64;
        let stale_before = now - ChronoDuration::seconds(timeout_secs);
        self.queue.recover_orphans(stale_before).await
    }

    pub async fn release_expired_reservations(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>, QueueError> {
        self.queue.release_expired_reservations(now).await
    }

    pub async fn tick_device(
        &self,
        device: &WorkerDevice,
    ) -> Result<DispatchTickResult, QueueError> {
        let Some(mut run) = self
            .queue
            .claim_next_run_with_policy(
                &device.device_id,
                &device.worker_id,
                &device.group_ids,
                device.allow_unpinned,
            )
            .await?
        else {
            return Ok(DispatchTickResult::Idle);
        };

        let mut step_order = run.current_step_order.map(|n| n + 1).unwrap_or(1);
        // A browser gate can appear before dispatch or after the click was sent.
        // Only retry an action that the browser explicitly blocked before dispatch.
        if is_browser(&device.device_id)
            && run.current_step_order.is_some()
            && let Some(previous) = self.queue.get_run_steps(&run.id).await?.last()
            && let Some(sent) = previous
                .observed_screen
                .as_ref()
                .and_then(|s| s["metadata"]["browser_action_sent"].as_bool())
        {
            if !sent {
                step_order = previous.step_order;
            } else if self
                .executor
                .describe_step(&run, step_order)
                .await
                .is_none()
            {
                return Ok(DispatchTickResult::Completed(
                    self.queue.complete_run(&run.id, None).await?,
                ));
            }
        }
        let mut flow_step_id: Option<String> = None;
        let mut step_name = format!("step_{step_order}");
        let mut intent = json!({
            "step_order": step_order,
            "action_type": "execute_step",
            "flow_id": run.flow_id,
        });
        let mut repeatable = false;

        if let Some(desc) = self.executor.describe_step(&run, step_order).await {
            step_name = desc.step_name;
            flow_step_id = desc.flow_step_id;
            intent = desc.intent;
            repeatable = desc.repeatable;
            if desc.current_app.is_some() || desc.current_child_flow_id.is_some() {
                let _ = self
                    .queue
                    .update_run_execution_context(
                        &run.id,
                        desc.current_app.as_deref(),
                        desc.current_child_flow_id.as_deref(),
                    )
                    .await;
            }
        }

        let hb_interval = (self.config.heartbeat_timeout / 3)
            .max(Duration::from_millis(200))
            .min(Duration::from_secs(15));

        for _ in 0..self.config.max_steps_per_tick {
            // Check external cancel / force-stop before issuing next action.
            let fresh = self.queue.get_run(&run.id).await?;
            if fresh.status != RunStatus::Running {
                return Ok(DispatchTickResult::StoppedExternally(fresh));
            }
            if fresh.pause_requested {
                let paused = self
                    .queue
                    .finalize_boundary_pause(&fresh.id, fresh.last_observed_screen.as_ref())
                    .await?;
                return Ok(DispatchTickResult::Paused(paused));
            }
            run = fresh;

            if let Some(desc) = self.executor.describe_step(&run, step_order).await {
                step_name = desc.step_name;
                flow_step_id = desc.flow_step_id;
                intent = desc.intent;
                repeatable = desc.repeatable;
                if desc.current_app.is_some() || desc.current_child_flow_id.is_some() {
                    let _ = self
                        .queue
                        .update_run_execution_context(
                            &run.id,
                            desc.current_app.as_deref(),
                            desc.current_child_flow_id.as_deref(),
                        )
                        .await;
                }
            }

            // A5.2: Persist step intent durably BEFORE issuing device action.
            let step = self
                .queue
                .record_step_intent(
                    &run.id,
                    RecordStepIntentRequest {
                        step_order,
                        step_name: step_name.clone(),
                        flow_step_id: flow_step_id.clone(),
                        attempt: 1,
                        intent: intent.clone(),
                        repeatable,
                        device_id: Some(device.device_id.clone()),
                    },
                )
                .await?;

            let req = StepExecutionRequest {
                run: run.clone(),
                step_order,
                step_name: step_name.clone(),
                flow_step_id: flow_step_id.clone(),
                intent: intent.clone(),
                repeatable,
                device_id: device.device_id.clone(),
            };

            let (hb_stop_tx, mut hb_stop_rx) = watch::channel(false);
            let hb_queue = self.queue.clone();
            let hb_run_id = run.id.clone();
            let hb_worker_id = device.worker_id.clone();
            let hb_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(hb_interval) => {
                            if *hb_stop_rx.borrow() {
                                break;
                            }
                            let _ = hb_queue.heartbeat(&hb_run_id, &hb_worker_id).await;
                        }
                        changed = hb_stop_rx.changed() => {
                            if changed.is_err() || *hb_stop_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            });

            let outcome = self.executor.execute_step(req).await;
            let _ = hb_stop_tx.send(true);
            let _ = hb_handle.await;

            // Immediately persist observed outcome after action returns.
            match outcome {
                StepExecutionOutcome::Completed {
                    output,
                    observed_screen,
                    screen_id,
                    has_more_steps,
                    next_step_name,
                    next_intent,
                    next_repeatable,
                    duration_ms,
                } => {
                    self.queue
                        .record_step_outcome(
                            &run.id,
                            RecordStepOutcomeRequest {
                                step_id: step.id,
                                status: "completed".to_owned(),
                                outcome_kind: StepOutcomeKind::Success,
                                screen_id,
                                output,
                                observed_screen: observed_screen.clone(),
                                duration_ms: Some(duration_ms),
                                error_code: None,
                                error_message: None,
                            },
                        )
                        .await?;

                    // Re-read run state to honor explicit boundary pause or external stop.
                    let after = self.queue.get_run(&run.id).await?;
                    if after.status != RunStatus::Running {
                        return Ok(DispatchTickResult::StoppedExternally(after));
                    }
                    if after.pause_requested {
                        let paused = self
                            .queue
                            .finalize_boundary_pause(
                                &after.id,
                                observed_screen
                                    .as_ref()
                                    .or(after.last_observed_screen.as_ref()),
                            )
                            .await?;
                        return Ok(DispatchTickResult::Paused(paused));
                    }

                    if !has_more_steps {
                        let completed = self.queue.complete_run(&run.id, None).await?;
                        return Ok(DispatchTickResult::Completed(completed));
                    }

                    step_order += 1;
                    flow_step_id = None;
                    step_name = next_step_name.unwrap_or_else(|| format!("step_{step_order}"));
                    intent = next_intent.unwrap_or_else(|| {
                        json!({
                            "step_order": step_order,
                            "action_type": "execute_step",
                            "flow_id": run.flow_id,
                        })
                    });
                    repeatable = next_repeatable;
                }
                StepExecutionOutcome::Failed {
                    error_code,
                    error_message,
                    observed_screen,
                    duration_ms,
                } => {
                    self.queue
                        .record_step_outcome(
                            &run.id,
                            RecordStepOutcomeRequest {
                                step_id: step.id,
                                status: "failed".to_owned(),
                                outcome_kind: StepOutcomeKind::Failed,
                                screen_id: None,
                                output: None,
                                observed_screen: observed_screen.clone(),
                                duration_ms: Some(duration_ms),
                                error_code: Some(error_code.clone()),
                                error_message: Some(error_message.clone()),
                            },
                        )
                        .await?;
                    let failed = self
                        .queue
                        .fail_run(
                            &run.id,
                            &error_code,
                            &error_message,
                            observed_screen.as_ref(),
                        )
                        .await?;
                    return Ok(DispatchTickResult::Failed(failed));
                }
                StepExecutionOutcome::UnknownOutcome {
                    error_code,
                    error_message,
                    observed_screen,
                    duration_ms,
                } => {
                    self.queue
                        .record_step_outcome(
                            &run.id,
                            RecordStepOutcomeRequest {
                                step_id: step.id,
                                status: "unknown".to_owned(),
                                outcome_kind: StepOutcomeKind::Unknown,
                                screen_id: None,
                                output: None,
                                observed_screen,
                                duration_ms: Some(duration_ms),
                                error_code: Some(error_code),
                                error_message: Some(error_message),
                            },
                        )
                        .await?;
                    let paused = self.queue.get_run(&run.id).await?;
                    return Ok(DispatchTickResult::PausedUnknownOutcome(paused));
                }
                StepExecutionOutcome::Disconnected {
                    reason,
                    observed_screen,
                    duration_ms,
                } => {
                    self.queue
                        .record_step_outcome(
                            &run.id,
                            RecordStepOutcomeRequest {
                                step_id: step.id,
                                status: "disconnected".to_owned(),
                                outcome_kind: StepOutcomeKind::Disconnected,
                                screen_id: None,
                                output: None,
                                observed_screen: observed_screen.clone(),
                                duration_ms: Some(duration_ms),
                                error_code: Some("device_disconnected".to_owned()),
                                error_message: Some(reason.clone()),
                            },
                        )
                        .await?;
                    let updated = self
                        .queue
                        .handle_disconnect(&run.id, &reason, observed_screen.as_ref())
                        .await?;
                    if updated.status == RunStatus::PausedUnknownOutcome {
                        return Ok(DispatchTickResult::PausedUnknownOutcome(updated));
                    }
                    return Ok(DispatchTickResult::Disconnected(updated));
                }
                StepExecutionOutcome::SignInRequired {
                    reason,
                    observed_screen,
                    duration_ms,
                } => {
                    self.queue
                        .record_step_outcome(
                            &run.id,
                            RecordStepOutcomeRequest {
                                step_id: step.id,
                                status: "waiting_for_sign_in".to_owned(),
                                outcome_kind: StepOutcomeKind::SignInRequired,
                                screen_id: None,
                                output: None,
                                observed_screen: observed_screen.clone(),
                                duration_ms: Some(duration_ms),
                                error_code: Some("sign_in_required".to_owned()),
                                error_message: Some(reason.clone()),
                            },
                        )
                        .await?;
                    let (updated, _notice) = self
                        .queue
                        .pause_for_sign_in(&run.id, &reason, observed_screen.as_ref())
                        .await?;
                    return Ok(DispatchTickResult::WaitingForSignIn(updated));
                }
                StepExecutionOutcome::DecisionRequired {
                    decision,
                    observed_screen,
                    duration_ms,
                } => {
                    self.queue
                        .record_step_outcome(
                            &run.id,
                            RecordStepOutcomeRequest {
                                step_id: step.id,
                                status: "waiting_for_decision".to_owned(),
                                outcome_kind: StepOutcomeKind::DecisionRequired,
                                screen_id: None,
                                output: None,
                                observed_screen: observed_screen.clone(),
                                duration_ms: Some(duration_ms),
                                error_code: Some("decision_required".to_owned()),
                                error_message: Some(decision.question.clone()),
                            },
                        )
                        .await?;
                    let mut req = decision;
                    if req.observed_screen.is_none() {
                        req.observed_screen = observed_screen;
                    }
                    let (updated, _pending, _notice) =
                        self.queue.pause_for_decision(&run.id, req, None).await?;
                    return Ok(DispatchTickResult::WaitingForDecision(updated));
                }
            }
        }

        let paused = self
            .queue
            .finalize_boundary_pause(&run.id, run.last_observed_screen.as_ref())
            .await?;
        Ok(DispatchTickResult::Paused(paused))
    }

    pub async fn run_once_parallel(
        &self,
        devices: &[WorkerDevice],
    ) -> Vec<(String, Result<DispatchTickResult, QueueError>)> {
        let mut handles = Vec::with_capacity(devices.len());
        for device in devices {
            let dispatcher = self.clone();
            let device_cloned = device.clone();
            handles.push(tokio::spawn(async move {
                let res = dispatcher.tick_device(&device_cloned).await;
                (device_cloned.device_id, res)
            }));
        }

        let mut results = Vec::with_capacity(handles.len());
        for handle in handles {
            match handle.await {
                Ok(pair) => results.push(pair),
                Err(join_err) => results.push((
                    "unknown".to_owned(),
                    Err(QueueError::Database(format!(
                        "worker task panicked: {join_err}"
                    ))),
                )),
            }
        }
        results
    }

    pub async fn run_loop(&self, devices: Vec<WorkerDevice>, mut shutdown: watch::Receiver<bool>) {
        let _ = self.recover_orphans(Utc::now()).await;

        loop {
            if *shutdown.borrow() {
                break;
            }

            let _ = self.release_expired_reservations(Utc::now()).await;
            let _ = self.run_once_parallel(&devices).await;

            tokio::select! {
                _ = tokio::time::sleep(self.config.poll_interval) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ExpandedStep {
    owner_flow_id: String,
    is_child_flow: bool,
    package_name: String,
    step: FlowStep,
}

fn step_to_adb_action(
    action_type: &str,
    selector: &Value,
    params: &Value,
    fallback_package: &str,
) -> Option<AdbAction> {
    let coord = |key: &str| -> Option<i32> {
        params
            .get(key)
            .or_else(|| selector.get(key))
            .and_then(|v| v.as_i64())
            .and_then(|n| i32::try_from(n).ok())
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
        "tap" => Some(AdbAction::Tap {
            x: coord("x").unwrap_or(0),
            y: coord("y").unwrap_or(0),
        }),
        "long_press" => Some(AdbAction::LongPress {
            x: coord("x").unwrap_or(0),
            y: coord("y").unwrap_or(0),
            duration_ms: params
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
        }),
        "double_tap" => Some(AdbAction::DoubleTap {
            x: coord("x").unwrap_or(0),
            y: coord("y").unwrap_or(0),
            interval_ms: params
                .get("interval_ms")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
        }),
        "swipe" => Some(AdbAction::Swipe {
            x1: coord("x1").unwrap_or(0),
            y1: coord("y1").unwrap_or(0),
            x2: coord("x2").unwrap_or(0),
            y2: coord("y2").unwrap_or(0),
            duration_ms: params
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
        }),
        "drag" => Some(AdbAction::Drag {
            x1: coord("x1").unwrap_or(0),
            y1: coord("y1").unwrap_or(0),
            x2: coord("x2").unwrap_or(0),
            y2: coord("y2").unwrap_or(0),
            duration_ms: params
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
        }),
        "type_text" => Some(AdbAction::TypeText {
            text: str_param("text").unwrap_or_default(),
        }),
        "clear_text" => Some(AdbAction::ClearText),
        "keyevent" => Some(AdbAction::Keyevent {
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
            Some(AdbAction::Keycombination { keycodes })
        }
        "back" => Some(AdbAction::Back),
        "home" => Some(AdbAction::Home),
        "recents" => Some(AdbAction::Recents),
        "launch_app" => Some(AdbAction::LaunchApp {
            package_name: str_param("package_name").unwrap_or_else(|| fallback_package.to_owned()),
            activity: str_param("activity"),
        }),
        "stop_app" => Some(AdbAction::StopApp {
            package_name: str_param("package_name").unwrap_or_else(|| fallback_package.to_owned()),
        }),
        "list_apps" => Some(AdbAction::ListApps {
            include_system: params.get("include_system").and_then(|v| v.as_bool()),
        }),
        "push_file" => Some(AdbAction::PushFile {
            local_path: str_param("local_path").unwrap_or_default(),
            remote_path: str_param("remote_path").unwrap_or_default(),
            scan_media: params
                .get("scan_media")
                .or_else(|| selector.get("scan_media"))
                .and_then(|v| v.as_bool()),
        }),
        "dump_hierarchy" => Some(AdbAction::DumpHierarchy),
        "screen_capture" => Some(AdbAction::ScreenCapture),
        _ => None,
    }
}

fn substitute_placeholders(val: &Value, vars: &HashMap<String, Value>) -> Value {
    static PLACEHOLDER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\{\{\s*([A-Za-z0-9_.-]+)\s*\}\}").expect("valid regex"));

    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), substitute_placeholders(v, vars));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_placeholders(item, vars))
                .collect(),
        ),
        Value::String(s) => {
            if let Some(cap) = PLACEHOLDER_RE.captures(s)
                && cap.get(0).is_some_and(|m| m.as_str() == s.trim())
                && let Some(key) = cap.get(1).map(|m| m.as_str())
                && let Some(replacement) = vars.get(key)
            {
                return replacement.clone();
            }
            let replaced = PLACEHOLDER_RE.replace_all(s, |caps: &regex::Captures<'_>| {
                let key = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                match vars.get(key) {
                    Some(Value::String(v)) => v.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::Bool(b)) => b.to_string(),
                    Some(Value::Null) => String::new(),
                    Some(other) => other.to_string(),
                    None => caps.get(0).map(|m| m.as_str()).unwrap_or("").to_owned(),
                }
            });
            Value::String(replaced.into_owned())
        }
        other => other.clone(),
    }
}

fn is_transport_disconnect(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    [
        "offline",
        "no authorized transport",
        "device not found",
        "not found",
        "connection closed",
        "broken pipe",
        "adb binary is unavailable",
        "protocol fault",
        "device disconnected",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn elements_ui_text(elements: &[ScreenElement]) -> String {
    elements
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
        .join(" ")
}

fn detect_unexpected_choice_prompt(
    xml: &str,
    elements: &[ScreenElement],
    expected_screen_id: Option<&str>,
) -> Option<(String, Vec<DecisionOption>)> {
    let lower = xml.to_ascii_lowercase();
    let looks_like_prompt = lower.contains("alerttitle")
        || lower.contains("choice_prompt")
        || lower.contains("dialog_prompt")
        || lower.contains("decision_prompt");
    if !looks_like_prompt {
        return None;
    }

    let mut prompt_text = String::new();
    let mut options = Vec::new();
    for el in elements {
        let rid = el.resource_id.as_deref().unwrap_or("").to_ascii_lowercase();
        if rid.contains("title") || rid.contains("message") || (!el.clickable && el.text.is_some())
        {
            if let Some(txt) = el.text.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && prompt_text.is_empty()
            {
                prompt_text = txt.to_owned();
            }
        } else if el.clickable {
            let label = el
                .text
                .as_deref()
                .or(el.content_desc.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(lbl) = label {
                let opt_id = el
                    .resource_id
                    .as_deref()
                    .and_then(|r| r.rsplit(':').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(lbl)
                    .to_ascii_lowercase()
                    .replace(char::is_whitespace, "_");
                options.push(DecisionOption {
                    id: opt_id,
                    label: lbl.to_owned(),
                    description: None,
                    action_hint: Some(json!({ "resource_id": el.resource_id })),
                    is_dangerous: false,
                });
            }
        }
    }

    if options.len() >= 2 && expected_screen_id.is_none() {
        let q = if prompt_text.is_empty() {
            "Unforeseen choice prompt detected on device".to_owned()
        } else {
            prompt_text
        };
        return Some((q, options));
    }
    None
}

#[derive(Clone)]
pub struct EngineStepExecutor {
    devices: DeviceService,
    flows: FlowService,
    queue: QueueService,
    recording: RecordingService,
}

impl EngineStepExecutor {
    pub fn new(devices: DeviceService) -> Self {
        let db = devices.db().clone();
        Self {
            devices,
            flows: FlowService::new(db.clone()),
            queue: QueueService::new(db.clone()),
            recording: RecordingService::new(db),
        }
    }

    async fn expand_flow_steps(&self, root_flow_id: &str) -> Result<Vec<ExpandedStep>, String> {
        let mut out = Vec::new();
        let mut visiting = HashSet::new();
        self.expand_recursive(root_flow_id, false, &mut visiting, &mut out)
            .await?;
        Ok(out)
    }

    fn expand_recursive<'a>(
        &'a self,
        flow_id: &'a str,
        is_child: bool,
        visiting: &'a mut HashSet<String>,
        out: &'a mut Vec<ExpandedStep>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if !visiting.insert(flow_id.to_owned()) {
                return Err(format!("Cycle detected expanding child flow '{flow_id}'."));
            }

            let flow = self
                .flows
                .get_flow(flow_id)
                .await
                .map_err(|e| e.to_string())?;
            let mut steps = flow.steps;
            steps.sort_by_key(|s| s.step_order);

            for step in steps {
                if let Some(ref child_id) = step.child_flow_id {
                    self.expand_recursive(child_id, true, visiting, out).await?;
                } else {
                    out.push(ExpandedStep {
                        owner_flow_id: flow.id.clone(),
                        is_child_flow: is_child,
                        package_name: flow.package_name.clone(),
                        step,
                    });
                }
            }

            visiting.remove(flow_id);
            Ok(())
        })
    }

    async fn collect_vars(&self, run: &Run) -> HashMap<String, Value> {
        let mut vars = HashMap::new();
        if let Some(obj) = run.input_payload.as_object() {
            for (k, v) in obj {
                vars.insert(k.clone(), v.clone());
            }
        }
        if let Ok(decisions) = self
            .queue
            .list_decisions(ListDecisionsQuery {
                status: None,
                run_id: Some(run.id.clone()),
                limit: Some(50),
            })
            .await
        {
            for dec in decisions {
                if dec.status == "applied" || dec.status == "answered" {
                    if let Some(sel) = dec.selected_option {
                        vars.insert(format!("decision_{}", dec.id), Value::String(sel.clone()));
                        vars.insert("selected_option".to_owned(), Value::String(sel));
                    }
                    if let Some(res_obj) =
                        dec.resolution_payload.and_then(|v| v.as_object().cloned())
                    {
                        for (k, v) in res_obj {
                            vars.insert(k, v);
                        }
                    }
                }
            }
        }
        vars
    }

    async fn capture_screen_snapshot(
        &self,
        device_id: &str,
        fallback_package: &str,
    ) -> Result<Option<ScreenSnapshot>, DeviceServiceError> {
        if is_browser(device_id) {
            return self
                .devices
                .capture_screen_snapshot(device_id, Some(fallback_package))
                .await;
        }
        let (_dev, _ep, _tt, out) = self
            .devices
            .execute_raw_adb_action(device_id, &AdbAction::DumpHierarchy)
            .await?;
        let Some(xml) = out.hierarchy_xml else {
            return Ok(None);
        };
        let pkg = extract_xml_package_name(&xml).unwrap_or_else(|| fallback_package.to_owned());
        let elements = parse_elements_from_xml(&xml);
        Ok(Some(ScreenSnapshot {
            package_name: pkg,
            activity_name: None,
            title: None,
            hierarchy_xml: Some(xml),
            elements,
            app_version: None,
            android_version: None,
            device_id: Some(device_id.to_owned()),
            metadata: json!({ "source": "engine_step_executor" }),
        }))
    }
}

fn browser_pause(mut screen: ScreenSnapshot, sent: bool, duration_ms: i64) -> StepExecutionOutcome {
    screen.metadata["browser_action_sent"] = Value::Bool(sent);
    let observed_screen = serde_json::to_value(&screen).ok();
    if screen.metadata["gate"] == "waiting_for_sign_in" {
        return StepExecutionOutcome::SignInRequired {
            reason: "Complete verification in the browser before resuming.".into(),
            observed_screen,
            duration_ms,
        };
    }
    let question = screen.metadata["question"]
        .as_str()
        .unwrap_or("Review the page and resolve the prompt in the browser before continuing.")
        .to_owned();
    let options = screen.metadata["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .enumerate()
        .map(|(i, label)| DecisionOption {
            id: format!("option_{}", i + 1),
            label: label.into(),
            description: None,
            action_hint: None,
            is_dangerous: false,
        })
        .collect();
    StepExecutionOutcome::DecisionRequired {
        decision: CreateDecisionRequest {
            decision_type: "browser_prompt".into(),
            question,
            options,
            run_step_id: None,
            reason: Some("manual_browser_decision".into()),
            wait_seconds: None,
            target_context: Some(json!({"app":screen.package_name})),
            observed_screen: observed_screen.clone(),
        },
        observed_screen,
        duration_ms,
    }
}

impl StepExecutor for EngineStepExecutor {
    fn describe_step<'a>(
        &'a self,
        run: &'a Run,
        step_order: i64,
    ) -> BoxFuture<'a, Option<StepDescriptor>> {
        Box::pin(async move {
            let flow_id = run.flow_id.as_deref()?;
            let expanded = self.expand_flow_steps(flow_id).await.ok()?;
            let idx = usize::try_from(step_order.saturating_sub(1)).ok()?;
            let item = expanded.get(idx)?;
            let vars = self.collect_vars(run).await;
            let selector = substitute_placeholders(&item.step.selector, &vars);
            let browser = browser_origin(Some(&item.package_name));
            let params = if browser {
                Value::Null
            } else {
                substitute_placeholders(&item.step.params, &vars)
            };
            let repeatable = item.step.repeatable
                && (!browser
                    || (!item.step.is_dangerous
                        && browser_replay_allowed(&item.step.action_type, &selector)));

            Some(StepDescriptor {
                step_name: item.step.name.clone(),
                flow_step_id: Some(item.step.id.clone()),
                intent: json!({
                    "step_order": step_order,
                    "flow_step_id": item.step.id,
                    "action_type": item.step.action_type,
                    "flow_id": item.owner_flow_id,
                    "selector": selector,
                    "params": params,
                }),
                repeatable,
                current_app: Some(item.package_name.clone()),
                current_child_flow_id: if item.is_child_flow {
                    Some(item.owner_flow_id.clone())
                } else {
                    None
                },
            })
        })
    }

    fn execute_step(&self, request: StepExecutionRequest) -> BoxFuture<'_, StepExecutionOutcome> {
        Box::pin(async move {
            let started = Instant::now();
            let elapsed_ms = |s: Instant| s.elapsed().as_millis() as i64;

            let Some(flow_id) = request.run.flow_id.as_deref() else {
                return StepExecutionOutcome::Failed {
                    error_code: "missing_flow_id".to_owned(),
                    error_message: "Run has no flow_id assigned for flow execution.".to_owned(),
                    observed_screen: None,
                    duration_ms: elapsed_ms(started),
                };
            };

            let expanded = match self.expand_flow_steps(flow_id).await {
                Ok(steps) => steps,
                Err(reason) => {
                    return StepExecutionOutcome::Failed {
                        error_code: "flow_expansion_failed".to_owned(),
                        error_message: reason,
                        observed_screen: None,
                        duration_ms: elapsed_ms(started),
                    };
                }
            };

            if expanded.is_empty() {
                return StepExecutionOutcome::Failed {
                    error_code: "empty_flow".to_owned(),
                    error_message: format!("Flow '{flow_id}' has no executable steps."),
                    observed_screen: None,
                    duration_ms: elapsed_ms(started),
                };
            }

            let step_idx = request.step_order.saturating_sub(1) as usize;
            let Some(item) = expanded.get(step_idx) else {
                return StepExecutionOutcome::Failed {
                    error_code: "step_out_of_range".to_owned(),
                    error_message: format!(
                        "Step order {} exceeds expanded flow length {}.",
                        request.step_order,
                        expanded.len()
                    ),
                    observed_screen: None,
                    duration_ms: elapsed_ms(started),
                };
            };

            let vars = self.collect_vars(&request.run).await;
            let selector = substitute_placeholders(&item.step.selector, &vars);
            let params = substitute_placeholders(&item.step.params, &vars);
            let action_lower = item.step.action_type.trim().to_ascii_lowercase();
            let next_item = expanded.get(step_idx + 1);

            let build_completed = |output: Option<Value>,
                                   observed_screen: Option<Value>,
                                   screen_id: Option<String>| {
                StepExecutionOutcome::Completed {
                    output,
                    observed_screen,
                    screen_id,
                    has_more_steps: next_item.is_some(),
                    next_step_name: next_item.map(|n| n.step.name.clone()),
                    next_intent: next_item.map(|n| {
                        json!({
                            "step_order": request.step_order + 1,
                            "flow_step_id": n.step.id,
                            "action_type": n.step.action_type,
                            "flow_id": n.owner_flow_id,
                        })
                    }),
                    next_repeatable: next_item.is_some_and(|n| n.step.repeatable),
                    duration_ms: elapsed_ms(started),
                }
            };

            match action_lower.as_str() {
                "wait" | "sleep" => {
                    let wait_ms = params
                        .get("duration_ms")
                        .or_else(|| params.get("ms"))
                        .and_then(|v| v.as_u64())
                        .or_else(|| {
                            params
                                .get("seconds")
                                .and_then(|v| v.as_u64())
                                .map(|s| s * 1000)
                        })
                        .unwrap_or(250)
                        .min(30_000);
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    let snap = self
                        .capture_screen_snapshot(&request.device_id, &item.package_name)
                        .await
                        .ok()
                        .flatten();
                    let obs_val = snap.as_ref().and_then(|s| serde_json::to_value(s).ok());
                    return build_completed(Some(json!({ "waited_ms": wait_ms })), obs_val, None);
                }
                "assert_screen" => {
                    let snap = match self
                        .capture_screen_snapshot(&request.device_id, &item.package_name)
                        .await
                    {
                        Ok(Some(s)) => s,
                        Ok(None) => {
                            return StepExecutionOutcome::UnknownOutcome {
                                error_code: "screen_capture_empty".to_owned(),
                                error_message: "Screen assertion could not capture UI hierarchy."
                                    .to_owned(),
                                observed_screen: None,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                        Err(DeviceServiceError::External(reason))
                            if is_transport_disconnect(&reason) =>
                        {
                            return StepExecutionOutcome::Disconnected {
                                reason,
                                observed_screen: None,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                        Err(err) => {
                            return StepExecutionOutcome::Failed {
                                error_code: "assert_screen_failed".to_owned(),
                                error_message: err.to_string(),
                                observed_screen: None,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                    };
                    let ui_text = elements_ui_text(&snap.elements);
                    let xml = snap.hierarchy_xml.as_deref().unwrap_or("");
                    if hierarchy_looks_like_sign_in(xml, &ui_text) {
                        return StepExecutionOutcome::SignInRequired {
                            reason:
                                "Sign-in or verification prompt detected during screen assertion."
                                    .to_owned(),
                            observed_screen: serde_json::to_value(&snap).ok(),
                            duration_ms: elapsed_ms(started),
                        };
                    }
                    if let Some(expected_text) = params.get("text").and_then(|v| v.as_str())
                        && !ui_text
                            .to_ascii_lowercase()
                            .contains(&expected_text.to_ascii_lowercase())
                        && !xml
                            .to_ascii_lowercase()
                            .contains(&expected_text.to_ascii_lowercase())
                    {
                        return StepExecutionOutcome::Failed {
                            error_code: "screen_assertion_mismatch".to_owned(),
                            error_message: format!(
                                "Expected text '{expected_text}' was not found on screen."
                            ),
                            observed_screen: serde_json::to_value(&snap).ok(),
                            duration_ms: elapsed_ms(started),
                        };
                    }
                    let matched_id = if let Some(exp_id) = item.step.expected_screen_id.as_deref() {
                        let screens = self
                            .recording
                            .list_screens(Some(&snap.package_name))
                            .await
                            .unwrap_or_default();
                        match match_screen(&snap, &screens) {
                            Some(m) if m.screen.id == exp_id => Some(m.screen.id),
                            _ => {
                                return StepExecutionOutcome::Failed {
                                    error_code: "expected_screen_mismatch".to_owned(),
                                    error_message: format!(
                                        "Observed screen did not match expected_screen_id '{exp_id}'."
                                    ),
                                    observed_screen: serde_json::to_value(&snap).ok(),
                                    duration_ms: elapsed_ms(started),
                                };
                            }
                        }
                    } else {
                        None
                    };
                    return build_completed(
                        Some(json!({ "asserted": true })),
                        serde_json::to_value(&snap).ok(),
                        matched_id,
                    );
                }
                "account_check" => {
                    let snap = match self
                        .capture_screen_snapshot(&request.device_id, &item.package_name)
                        .await
                    {
                        Ok(Some(s)) => s,
                        Ok(None) => {
                            return StepExecutionOutcome::UnknownOutcome {
                                error_code: "account_check_unreadable".to_owned(),
                                error_message: "Unable to read UI hierarchy for account check."
                                    .to_owned(),
                                observed_screen: None,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                        Err(DeviceServiceError::External(reason))
                            if is_transport_disconnect(&reason) =>
                        {
                            return StepExecutionOutcome::Disconnected {
                                reason,
                                observed_screen: None,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                        Err(err) => {
                            return StepExecutionOutcome::Failed {
                                error_code: "account_check_failed".to_owned(),
                                error_message: err.to_string(),
                                observed_screen: None,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                    };
                    let ui_text = elements_ui_text(&snap.elements);
                    let xml = snap.hierarchy_xml.as_deref().unwrap_or("");
                    if hierarchy_looks_like_sign_in(xml, &ui_text) {
                        return StepExecutionOutcome::SignInRequired {
                            reason: "Account check encountered sign-in/verification screen."
                                .to_owned(),
                            observed_screen: serde_json::to_value(&snap).ok(),
                            duration_ms: elapsed_ms(started),
                        };
                    }
                    let expected_handle = params
                        .get("expected_handle")
                        .and_then(|v| v.as_str())
                        .or_else(|| {
                            request
                                .run
                                .account_check
                                .as_ref()
                                .and_then(|a| a.expected_handle.as_deref())
                        });
                    if let Some(handle) = expected_handle
                        && !ui_text
                            .to_ascii_lowercase()
                            .contains(&handle.to_ascii_lowercase())
                        && !xml
                            .to_ascii_lowercase()
                            .contains(&handle.to_ascii_lowercase())
                    {
                        return StepExecutionOutcome::Failed {
                            error_code: "account_mismatch".to_owned(),
                            error_message: format!(
                                "Expected account handle '{handle}' not observed in UI."
                            ),
                            observed_screen: serde_json::to_value(&snap).ok(),
                            duration_ms: elapsed_ms(started),
                        };
                    }
                    return build_completed(
                        Some(json!({ "account_verified": true })),
                        serde_json::to_value(&snap).ok(),
                        None,
                    );
                }
                "decision" | "prompt_decision" => {
                    let question = params
                        .get("question")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Caller decision required.")
                        .to_owned();
                    let decision_type = params
                        .get("decision_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("step_decision")
                        .to_owned();
                    let options: Vec<DecisionOption> = params
                        .get("options")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    return StepExecutionOutcome::DecisionRequired {
                        decision: CreateDecisionRequest {
                            decision_type,
                            question,
                            options,
                            run_step_id: None,
                            reason: Some("step_requested_decision".to_owned()),
                            wait_seconds: params.get("wait_seconds").and_then(|v| v.as_i64()),
                            target_context: item
                                .step
                                .expected_screen_id
                                .as_ref()
                                .map(|sid| json!({ "app": item.package_name, "screen_id": sid })),
                            observed_screen: None,
                        },
                        observed_screen: None,
                        duration_ms: elapsed_ms(started),
                    };
                }
                _ => {}
            }

            let from_snap = match self
                .capture_screen_snapshot(&request.device_id, &item.package_name)
                .await
            {
                Ok(snap) => snap,
                Err(DeviceServiceError::External(reason)) if is_transport_disconnect(&reason) => {
                    return StepExecutionOutcome::Disconnected {
                        reason,
                        observed_screen: None,
                        duration_ms: elapsed_ms(started),
                    };
                }
                Err(_) => None,
            };

            let (action_res, after_snap) = if is_browser(&request.device_id) {
                let browser = match self.devices.browser_for(&request.device_id).await {
                    Ok(adapter) => adapter,
                    Err(err) => {
                        return StepExecutionOutcome::Failed {
                            error_code: "browser_unavailable".into(),
                            error_message: err.to_string(),
                            observed_screen: None,
                            duration_ms: elapsed_ms(started),
                        };
                    }
                };
                let browser_params = browser_flow_params(params.clone(), &item.package_name);
                match browser
                    .execute(
                        &request.device_id,
                        &action_lower,
                        &selector,
                        &browser_params,
                    )
                    .await
                {
                    Ok(result) => {
                        if result.screen.metadata["gate"].is_string() {
                            return browser_pause(result.screen, true, elapsed_ms(started));
                        }
                        (
                            json!({"device_id":request.device_id, "transport_type":"cdp"}),
                            Some(result.screen),
                        )
                    }
                    Err(BrowserError::Gate(screen)) => {
                        return browser_pause(*screen, false, elapsed_ms(started));
                    }
                    Err(err) => {
                        let observed_screen = from_snap
                            .as_ref()
                            .and_then(|s| serde_json::to_value(s).ok());
                        if matches!(
                            err,
                            BrowserError::Disconnected
                                | BrowserError::Timeout
                                | BrowserError::Protocol(_)
                        ) {
                            return StepExecutionOutcome::UnknownOutcome {
                                error_code: "browser_outcome_unknown".into(),
                                error_message: err.to_string(),
                                observed_screen,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                        return StepExecutionOutcome::Failed {
                            error_code: "browser_command_failed".into(),
                            error_message: err.to_string(),
                            observed_screen,
                            duration_ms: elapsed_ms(started),
                        };
                    }
                }
            } else {
                let Some(adb_action) = step_to_adb_action(
                    &item.step.action_type,
                    &selector,
                    &params,
                    &item.package_name,
                ) else {
                    return StepExecutionOutcome::Failed {
                        error_code: "unsupported_step_action".to_owned(),
                        error_message: format!(
                            "Unsupported step action_type '{}'.",
                            item.step.action_type
                        ),
                        observed_screen: None,
                        duration_ms: elapsed_ms(started),
                    };
                };

                let action_res = match self
                    .devices
                    .execute_raw_adb_action(&request.device_id, &adb_action)
                    .await
                {
                    Ok((_dev, ep, tt, out)) => json!({
                        "device_id": request.device_id,
                        "endpoint": ep,
                        "transport_type": tt,
                        "output": out,
                    }),
                    Err(DeviceServiceError::External(reason))
                        if is_transport_disconnect(&reason) =>
                    {
                        return StepExecutionOutcome::Disconnected {
                            reason,
                            observed_screen: from_snap
                                .as_ref()
                                .and_then(|s| serde_json::to_value(s).ok()),
                            duration_ms: elapsed_ms(started),
                        };
                    }
                    Err(err) => {
                        return StepExecutionOutcome::Failed {
                            error_code: "adb_command_failed".to_owned(),
                            error_message: err.to_string(),
                            observed_screen: from_snap
                                .as_ref()
                                .and_then(|s| serde_json::to_value(s).ok()),
                            duration_ms: elapsed_ms(started),
                        };
                    }
                };

                let after_snap = if matches!(adb_action, AdbAction::DumpHierarchy) {
                    action_res
                        .get("output")
                        .and_then(|o| o.get("hierarchy_xml"))
                        .and_then(|v| v.as_str())
                        .map(|xml| {
                            let pkg = extract_xml_package_name(xml)
                                .unwrap_or_else(|| item.package_name.clone());
                            ScreenSnapshot {
                                package_name: pkg,
                                activity_name: None,
                                title: None,
                                hierarchy_xml: Some(xml.to_owned()),
                                elements: parse_elements_from_xml(xml),
                                app_version: None,
                                android_version: None,
                                device_id: Some(request.device_id.clone()),
                                metadata: json!({ "source": "engine_step_executor" }),
                            }
                        })
                } else {
                    match self
                        .capture_screen_snapshot(&request.device_id, &item.package_name)
                        .await
                    {
                        Ok(snap) => snap,
                        Err(DeviceServiceError::External(reason))
                            if is_transport_disconnect(&reason) =>
                        {
                            return StepExecutionOutcome::Disconnected {
                                reason,
                                observed_screen: None,
                                duration_ms: elapsed_ms(started),
                            };
                        }
                        Err(_) => None,
                    }
                };

                (action_res, after_snap)
            };
            if !is_browser(&request.device_id)
                && let Some(ref snap) = after_snap
            {
                let ui_text = elements_ui_text(&snap.elements);
                let xml = snap.hierarchy_xml.as_deref().unwrap_or("");
                if hierarchy_looks_like_sign_in(xml, &ui_text) {
                    return StepExecutionOutcome::SignInRequired {
                        reason: "Sign-in, 2FA, or CAPTCHA screen observed after step action."
                            .to_owned(),
                        observed_screen: serde_json::to_value(snap).ok(),
                        duration_ms: elapsed_ms(started),
                    };
                }
                if let Some((question, options)) = detect_unexpected_choice_prompt(
                    xml,
                    &snap.elements,
                    item.step.expected_screen_id.as_deref(),
                ) {
                    return StepExecutionOutcome::DecisionRequired {
                        decision: CreateDecisionRequest {
                            decision_type: "unexpected_dialog".to_owned(),
                            question,
                            options,
                            run_step_id: None,
                            reason: Some("unexpected_choice_prompt".to_owned()),
                            wait_seconds: None,
                            target_context: item
                                .step
                                .expected_screen_id
                                .as_ref()
                                .map(|sid| json!({ "app": snap.package_name, "screen_id": sid })),
                            observed_screen: serde_json::to_value(snap).ok(),
                        },
                        observed_screen: serde_json::to_value(snap).ok(),
                        duration_ms: elapsed_ms(started),
                    };
                }
            }

            let mut matched_screen_id: Option<String> = None;
            let mut outcome_kind = ActionOutcomeKind::CommandSent;

            if let Some(ref snap) = after_snap {
                let screens = self
                    .recording
                    .list_screens(Some(&snap.package_name))
                    .await
                    .unwrap_or_default();
                if let Some(matched) = match_screen(snap, &screens) {
                    matched_screen_id = Some(matched.screen.id);
                }
                if let Some(expected_id) = item.step.expected_screen_id.as_deref() {
                    if matched_screen_id.as_deref() == Some(expected_id) {
                        outcome_kind = ActionOutcomeKind::ConfirmedArrival;
                    } else {
                        outcome_kind = ActionOutcomeKind::WrongScreen;
                    }
                } else if !is_browser(&request.device_id) {
                    outcome_kind = ActionOutcomeKind::ConfirmedArrival;
                }
            } else if item.step.expected_screen_id.is_some() {
                outcome_kind = ActionOutcomeKind::Unknown;
            }

            let action_pkg = after_snap
                .as_ref()
                .map(|s| s.package_name.clone())
                .unwrap_or_else(|| item.package_name.clone());

            let obs = ScreenObservation {
                id: None,
                user_uuid_id: request.run.user_uuid_id.clone(),
                run_id: Some(request.run.id.clone()),
                device_id: Some(request.device_id.clone()),
                package_name: action_pkg,
                app_version: None,
                android_version: None,
                from_screen: from_snap,
                from_screen_id: None,
                to_screen: after_snap.clone(),
                to_screen_id: None,
                expected_screen_id: item.step.expected_screen_id.clone(),
                transition_id: None,
                action_type: item.step.action_type.clone(),
                selector: selector.clone(),
                action_payload: if is_browser(&request.device_id) {
                    json!({})
                } else {
                    params.clone()
                },
                outcome_kind,
                duration_ms: elapsed_ms(started),
                recovery_ms: 0,
                repeatable: item.step.repeatable,
                is_dangerous: item.step.is_dangerous,
                is_relaunch: action_lower == "launch_app",
                context: json!({
                    "source": "engine_step_executor",
                    "flow_id": item.owner_flow_id,
                    "flow_step_id": item.step.id,
                }),
                observed_at: Some(Utc::now()),
            };
            let recorded_to_screen_id = match self.recording.record_observation(&obs).await {
                Ok(res) => res.to_screen.map(|s| s.id).or(matched_screen_id),
                Err(err) => {
                    logs::warning(
                        "tasks.dispatcher",
                        &format!("Failed to record step observation: {err}"),
                    );
                    matched_screen_id
                }
            };

            let after_val = after_snap
                .as_ref()
                .and_then(|s| serde_json::to_value(s).ok());
            if let Some(expected_id) = item.step.expected_screen_id.as_deref() {
                match outcome_kind {
                    ActionOutcomeKind::ConfirmedArrival => {}
                    ActionOutcomeKind::Unknown => {
                        return StepExecutionOutcome::UnknownOutcome {
                            error_code: "arrival_unverified".to_owned(),
                            error_message: format!(
                                "Expected screen '{expected_id}' could not be verified (no hierarchy captured)."
                            ),
                            observed_screen: after_val,
                            duration_ms: elapsed_ms(started),
                        };
                    }
                    _ => {
                        return StepExecutionOutcome::Failed {
                            error_code: "wrong_screen_observed".to_owned(),
                            error_message: format!(
                                "Observed screen {:?} did not match expected screen '{expected_id}'.",
                                recorded_to_screen_id
                            ),
                            observed_screen: after_val,
                            duration_ms: elapsed_ms(started),
                        };
                    }
                }
            }

            build_completed(Some(action_res), after_val, recorded_to_screen_id)
        })
    }
}

#[derive(Clone)]
pub struct DispatcherTask {
    dispatcher: QueueDispatcher,
    devices: DeviceService,
    config: DispatcherConfig,
    active_workers: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    last_discovery: Arc<Mutex<Option<Instant>>>,
    last_maintenance: Arc<Mutex<Option<Instant>>>,
}

impl DispatcherTask {
    pub fn new(devices: DeviceService, queue: QueueService, config: DispatcherConfig) -> Self {
        let executor = Arc::new(EngineStepExecutor::new(devices.clone()));
        let dispatcher = QueueDispatcher::new(queue, executor, config.clone());
        Self {
            dispatcher,
            devices,
            config,
            active_workers: Arc::new(Mutex::new(HashMap::new())),
            last_discovery: Arc::new(Mutex::new(None)),
            last_maintenance: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_executor(
        devices: DeviceService,
        queue: QueueService,
        executor: Arc<dyn StepExecutor>,
        config: DispatcherConfig,
    ) -> Self {
        let dispatcher = QueueDispatcher::new(queue, executor, config.clone());
        Self {
            dispatcher,
            devices,
            config,
            active_workers: Arc::new(Mutex::new(HashMap::new())),
            last_discovery: Arc::new(Mutex::new(None)),
            last_maintenance: Arc::new(Mutex::new(None)),
        }
    }

    fn reap_finished_workers(&self) {
        if let Ok(mut map) = self.active_workers.lock() {
            map.retain(|_, handle| !handle.is_finished());
        }
    }

    pub async fn wait_active_workers(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let Ok(mut map) = self.active_workers.lock() else {
                return;
            };
            map.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            let _ = handle.await;
        }
    }

    pub async fn run_once(&self) {
        let _ = self.run_once_inner().await;
    }

    async fn run_once_inner(&self) -> bool {
        self.reap_finished_workers();

        if self.config.auto_discover {
            let due =
                self.last_discovery.lock().ok().is_none_or(|g| {
                    g.is_none_or(|t| t.elapsed() >= self.config.discovery_interval)
                });
            if due {
                if let Err(err) = self.devices.discover_devices(None).await {
                    logs::debug(
                        "tasks.dispatcher",
                        &format!("Periodic device discovery skipped: {err}"),
                    );
                }
                if let Ok(mut guard) = self.last_discovery.lock() {
                    *guard = Some(Instant::now());
                }
            }
        }

        let maintenance_due = self
            .last_maintenance
            .lock()
            .ok()
            .is_none_or(|g| g.is_none_or(|t| t.elapsed() >= self.config.discovery_interval));
        if maintenance_due {
            let now = Utc::now();
            if let Err(err) = self.dispatcher.release_expired_reservations(now).await {
                logs::warning(
                    "tasks.dispatcher",
                    &format!("Failed to release expired reservations: {err}"),
                );
            }
            if let Err(err) = self.devices.release_idle_emulators(now).await {
                logs::warning(
                    "tasks.dispatcher",
                    &format!("Failed to release idle emulators: {err}"),
                );
            }
            if let Ok(mut guard) = self.last_maintenance.lock() {
                *guard = Some(Instant::now());
            }
        }

        let queued_runs = self
            .dispatcher
            .queue()
            .list_runs(ListRunsQuery {
                status: Some("queued".to_owned()),
                limit: Some(100),
                offset: Some(0),
                ..Default::default()
            })
            .await
            .unwrap_or_default();

        let has_active_workers = self
            .active_workers
            .lock()
            .map(|m| !m.is_empty())
            .unwrap_or(false);

        if queued_runs.is_empty() {
            return has_active_workers;
        }

        let policy = match self.devices.get_allocation_policy().await {
            Ok(p) => p,
            Err(err) => {
                logs::warning(
                    "tasks.dispatcher",
                    &format!("Failed to load allocation policy: {err}"),
                );
                return true;
            }
        };
        let capacity = self.devices.host_capacity().await.ok();
        let devices = match self.devices.list_devices().await {
            Ok(list) => list,
            Err(err) => {
                logs::warning(
                    "tasks.dispatcher",
                    &format!("Failed to list devices for dispatch: {err}"),
                );
                return true;
            }
        };

        let policy_selected: HashSet<&str> = policy
            .selected_device_ids
            .iter()
            .map(String::as_str)
            .collect();

        let running_emulators = devices
            .iter()
            .filter(|d| d.is_emulator && d.state == "authorized")
            .count()
            .max(capacity.as_ref().map(|c| c.running_emulators).unwrap_or(0));

        let host_allows_emulator = capacity.as_ref().is_none_or(|cap| {
            cap.cpu_percent <= policy.max_cpu_percent
                && cap.available_memory_mb >= policy.min_free_memory_mb
        });

        let active_ids: HashSet<String> = self
            .active_workers
            .lock()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        let mut workers = Vec::new();
        for d in &devices {
            if d.platform == "browser" && !self.devices.browser_enabled() {
                continue;
            }
            if active_ids.contains(&d.id) {
                continue;
            }
            if !d.is_active
                || (policy.require_healthy_transport && d.state != "authorized")
                || d.identity_status == IdentityStatus::WaitingIdentityConfirmation
            {
                continue;
            }

            let explicitly_selected = d.manual_selected || policy_selected.contains(d.id.as_str());
            let has_pinned_run = queued_runs
                .iter()
                .any(|r| r.device_id.as_deref() == Some(d.id.as_str()));

            let policy_allows_unpinned = match policy.mode {
                AllocationMode::Manual => explicitly_selected,
                AllocationMode::Automatic => {
                    if !d.automatic_allocation && !explicitly_selected {
                        false
                    } else if d.is_emulator {
                        (running_emulators as i64) <= policy.max_parallel_emulators
                            && host_allows_emulator
                    } else {
                        true
                    }
                }
            };

            if !policy_allows_unpinned && !has_pinned_run {
                continue;
            }

            let worker_id = format!("engine-worker-{}", d.id);
            workers.push(
                WorkerDevice::new(d.id.clone(), worker_id, d.group_ids.clone())
                    .with_allow_unpinned(policy_allows_unpinned),
            );
        }

        // Auto-start an eligible AVD in automatic mode when queued demand has no eligible worker
        // and host capacity permits another parallel emulator.
        if workers.is_empty()
            && queued_runs
                .iter()
                .any(|run| !browser_origin(run.current_app.as_deref()))
            && active_ids.is_empty()
            && policy.mode == AllocationMode::Automatic
            && (running_emulators as i64) < policy.max_parallel_emulators
            && host_allows_emulator
            && let Ok(emu_list) = self.devices.list_emulators().await
            && let Some(avd) = emu_list.avds.into_iter().find(|a| !a.is_running)
        {
            if let Err(err) = self.devices.start_emulator(&avd.name).await {
                logs::debug(
                    "tasks.dispatcher",
                    &format!("Auto-start AVD '{}' skipped: {err}", avd.name),
                );
            } else {
                logs::info(
                    "tasks.dispatcher",
                    &format!("Auto-started AVD '{}' for queued demand", avd.name),
                );
            }
        }

        for worker in workers {
            let dispatcher = self.dispatcher.clone();
            let dev_id = worker.device_id.clone();
            let handle = tokio::spawn(async move {
                if let Err(err) = dispatcher.tick_device(&worker).await {
                    logs::warning(
                        "tasks.dispatcher",
                        &format!(
                            "Worker tick failed for device '{}': {err}",
                            worker.device_id
                        ),
                    );
                }
            });
            if let Ok(mut map) = self.active_workers.lock() {
                map.insert(dev_id, handle);
            }
        }

        true
    }

    pub fn spawn(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
        tokio::spawn(async move {
            logs::info("tasks.dispatcher", "Background dispatcher task started");
            match self.dispatcher.recover_orphans(Utc::now()).await {
                Ok(recovered) if !recovered.is_empty() => {
                    logs::info(
                        "tasks.dispatcher",
                        &format!("Recovered {} orphaned run(s) on startup", recovered.len()),
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    logs::warning(
                        "tasks.dispatcher",
                        &format!("Startup orphan recovery failed: {err}"),
                    );
                }
            }

            loop {
                if *shutdown.borrow() {
                    break;
                }

                let active_or_queued = self.run_once_inner().await;
                let sleep_duration = if active_or_queued {
                    self.config.poll_interval
                } else {
                    self.config.poll_interval.max(Duration::from_secs(1))
                };

                tokio::select! {
                    _ = tokio::time::sleep(sleep_duration) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }

            self.wait_active_workers().await;
            logs::info("tasks.dispatcher", "Background dispatcher task stopped");
        })
    }
}
