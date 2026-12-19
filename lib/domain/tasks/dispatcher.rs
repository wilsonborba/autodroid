use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::core::logs;
use crate::dal::local::adb::AdbAction;
use crate::domain::models::device::{DeviceActionRequest, IdentityStatus};
use crate::domain::models::queue::{
    CreateDecisionRequest, RecordStepIntentRequest, RecordStepOutcomeRequest, Run, RunStatus,
    StepOutcomeKind,
};
use crate::domain::services::devices::{DeviceService, DeviceServiceError};
use crate::domain::services::flows::FlowService;
use crate::domain::services::queue::{QueueError, QueueService};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct WorkerDevice {
    pub device_id: String,
    pub worker_id: String,
    pub group_ids: Vec<String>,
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
        }
    }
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
}

#[derive(Debug, Clone)]
pub struct DispatcherConfig {
    pub poll_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub max_steps_per_tick: usize,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            heartbeat_timeout: Duration::from_secs(60),
            max_steps_per_tick: 64,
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
            .claim_next_run(&device.device_id, &device.worker_id, &device.group_ids)
            .await?
        else {
            return Ok(DispatchTickResult::Idle);
        };

        let mut step_order = run.current_step_order.map(|n| n + 1).unwrap_or(1);
        let mut step_name = format!("step_{step_order}");
        let mut intent = json!({
            "step_order": step_order,
            "action_type": "execute_step",
            "flow_id": run.flow_id,
        });
        let mut repeatable = false;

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

            // A5.2: Persist step intent durably BEFORE issuing device action.
            let step = self
                .queue
                .record_step_intent(
                    &run.id,
                    RecordStepIntentRequest {
                        step_order,
                        step_name: step_name.clone(),
                        flow_step_id: None,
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
                flow_step_id: None,
                intent: intent.clone(),
                repeatable,
                device_id: device.device_id.clone(),
            };

            let outcome = self.executor.execute_step(req).await;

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
                    // record_step_outcome automatically pauses run to paused_unknown_outcome.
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
        "type_text" => Some(AdbAction::TypeText {
            text: str_param("text").unwrap_or_default(),
        }),
        "keyevent" => Some(AdbAction::Keyevent {
            keycode: str_param("keycode").unwrap_or_else(|| "KEYCODE_ENTER".to_owned()),
        }),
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
        "dump_hierarchy" => Some(AdbAction::DumpHierarchy),
        "screen_capture" => Some(AdbAction::ScreenCapture),
        _ => None,
    }
}

#[derive(Clone)]
pub struct EngineStepExecutor {
    devices: DeviceService,
    flows: FlowService,
}

impl EngineStepExecutor {
    pub fn new(devices: DeviceService) -> Self {
        let flows = FlowService::new(devices.db().clone());
        Self { devices, flows }
    }
}

impl StepExecutor for EngineStepExecutor {
    fn execute_step(&self, request: StepExecutionRequest) -> BoxFuture<'_, StepExecutionOutcome> {
        Box::pin(async move {
            let started = Instant::now();
            let Some(flow_id) = request.run.flow_id.as_deref() else {
                return StepExecutionOutcome::Completed {
                    output: Some(json!({ "executed": true })),
                    observed_screen: None,
                    screen_id: None,
                    has_more_steps: false,
                    next_step_name: None,
                    next_intent: None,
                    next_repeatable: false,
                    duration_ms: started.elapsed().as_millis() as i64,
                };
            };

            let flow = match self.flows.get_flow(flow_id).await {
                Ok(flow) => flow,
                Err(err) => {
                    return StepExecutionOutcome::Failed {
                        error_code: "flow_not_found".to_owned(),
                        error_message: err.to_string(),
                        observed_screen: None,
                        duration_ms: started.elapsed().as_millis() as i64,
                    };
                }
            };

            let step_idx = request.step_order.saturating_sub(1) as usize;
            let Some(step) = flow.steps.get(step_idx) else {
                return StepExecutionOutcome::Completed {
                    output: Some(json!({ "flow_id": flow.id, "completed": true })),
                    observed_screen: None,
                    screen_id: None,
                    has_more_steps: false,
                    next_step_name: None,
                    next_intent: None,
                    next_repeatable: false,
                    duration_ms: started.elapsed().as_millis() as i64,
                };
            };

            let mut output_json = json!({
                "flow_id": flow.id,
                "step_id": step.id,
                "action_type": step.action_type,
            });

            if let Some(adb_action) = step_to_adb_action(
                &step.action_type,
                &step.selector,
                &step.params,
                &flow.package_name,
            ) {
                let action_req = DeviceActionRequest {
                    action: adb_action,
                    package_name: Some(flow.package_name.clone()),
                    from_screen: None,
                    to_screen: None,
                    from_screen_id: None,
                    to_screen_id: step.expected_screen_id.clone(),
                    selector: Some(step.selector.clone()),
                };
                match self
                    .devices
                    .execute_device_action(&request.device_id, &action_req)
                    .await
                {
                    Ok(res) => {
                        output_json = serde_json::to_value(res).unwrap_or(output_json);
                    }
                    Err(DeviceServiceError::External(reason)) => {
                        return StepExecutionOutcome::Disconnected {
                            reason,
                            observed_screen: None,
                            duration_ms: started.elapsed().as_millis() as i64,
                        };
                    }
                    Err(err) => {
                        return StepExecutionOutcome::Failed {
                            error_code: "step_execution_failed".to_owned(),
                            error_message: err.to_string(),
                            observed_screen: None,
                            duration_ms: started.elapsed().as_millis() as i64,
                        };
                    }
                }
            }

            let next_step = flow.steps.get(step_idx + 1);
            StepExecutionOutcome::Completed {
                output: Some(output_json),
                observed_screen: None,
                screen_id: step.expected_screen_id.clone(),
                has_more_steps: next_step.is_some(),
                next_step_name: next_step.map(|s| s.name.clone()),
                next_intent: next_step.map(|s| {
                    json!({
                        "step_order": s.step_order,
                        "action_type": s.action_type,
                        "flow_id": flow.id,
                    })
                }),
                next_repeatable: next_step.is_some_and(|s| s.repeatable),
                duration_ms: started.elapsed().as_millis() as i64,
            }
        })
    }
}

#[derive(Clone)]
pub struct DispatcherTask {
    dispatcher: QueueDispatcher,
    devices: DeviceService,
    config: DispatcherConfig,
}

impl DispatcherTask {
    pub fn new(devices: DeviceService, queue: QueueService, config: DispatcherConfig) -> Self {
        let executor = Arc::new(EngineStepExecutor::new(devices.clone()));
        let dispatcher = QueueDispatcher::new(queue, executor, config.clone());
        Self {
            dispatcher,
            devices,
            config,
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
        }
    }

    pub async fn run_once(&self) {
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

        let devices = match self.devices.list_devices().await {
            Ok(list) => list,
            Err(err) => {
                logs::warning(
                    "tasks.dispatcher",
                    &format!("Failed to list devices for dispatch: {err}"),
                );
                return;
            }
        };

        let workers: Vec<WorkerDevice> = devices
            .into_iter()
            .filter(|d| {
                d.is_active
                    && d.state == "authorized"
                    && d.identity_status != IdentityStatus::WaitingIdentityConfirmation
            })
            .map(|d| {
                let worker_id = format!("engine-worker-{}", d.id);
                WorkerDevice::new(d.id, worker_id, d.group_ids)
            })
            .collect();

        if !workers.is_empty() {
            let _ = self.dispatcher.run_once_parallel(&workers).await;
        }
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

                self.run_once().await;

                tokio::select! {
                    _ = tokio::time::sleep(self.config.poll_interval) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }

            logs::info("tasks.dispatcher", "Background dispatcher task stopped");
        })
    }
}
