use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::core::logs;
use crate::dal::DbPool;
use crate::dal::local::adb::{WifiConnectRequest, WifiPairRequest};
use crate::dal::remote::CloudClient;
use crate::domain::models::device::{
    ConfirmIdentityRequest, CreateDeviceGroupRequest as LocalCreateDeviceGroupRequest,
    DeviceActionRequest, UpdateAllocationPolicyRequest as LocalUpdateAllocationPolicyRequest,
    UpdateDeviceGroupRequest as LocalUpdateDeviceGroupRequest,
};
use crate::domain::models::queue::{
    AnswerDecisionRequest as LocalAnswerDecisionRequest, CreateInputSetRequest, ListDecisionsQuery,
    ListInputSetsQuery, ListRunsQuery, PauseRunRequest, ResumeRunRequest, SubmitFeedbackRequest,
    SubmitRunRequest, UpdateInputSetRequest, UpdateQueueSettingsRequest,
};
use crate::domain::models::{
    BenchmarkTaskSpec, CloudCommandView, CloudDecisionReport, CloudDeviceGroupReport,
    CloudDeviceReport, CloudEngineCatalog, CloudHeartbeatRequest, CloudRunReport, CloudStatsReport,
    CommandResultRequest, ComposeRunRequest, CreateFlowRequest, CreateSharedStepRequest,
    ExecuteFlowRequest, NavigateRouteRequest, RoutePlanRequest, UpdateFlowRequest,
};
use crate::domain::services::LocalCloudService;
use crate::domain::services::devices::{DeviceService, DeviceServiceError};
use crate::domain::services::flows::{FlowError, FlowService, ScriptedDeviceDriver};
use crate::domain::services::planner::{PlannerError, run_planner_benchmark};
use crate::domain::services::queue::{QueueError, QueueService};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct CommandExecutionOutcome {
    pub success: bool,
    pub result: Value,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

impl CommandExecutionOutcome {
    pub fn succeeded(result: Value) -> Self {
        Self {
            success: true,
            result,
            error_code: None,
            error_message: None,
        }
    }

    pub fn failed(error_code: impl Into<String>, error_message: impl Into<String>) -> Self {
        Self {
            success: false,
            result: Value::Null,
            error_code: Some(error_code.into()),
            error_message: Some(error_message.into()),
        }
    }
}

pub trait RemoteCommandHandler: Send + Sync {
    fn handle_command<'a>(
        &'a self,
        command: &'a CloudCommandView,
    ) -> BoxFuture<'a, CommandExecutionOutcome>;
}

pub trait HeartbeatSnapshotProvider: Send + Sync {
    fn snapshot<'a>(&'a self) -> BoxFuture<'a, CloudHeartbeatRequest>;
}

#[derive(Debug, Default, Clone)]
pub struct DefaultSnapshotProvider;

impl HeartbeatSnapshotProvider for DefaultSnapshotProvider {
    fn snapshot<'a>(&'a self) -> BoxFuture<'a, CloudHeartbeatRequest> {
        Box::pin(async { CloudHeartbeatRequest::default() })
    }
}

#[derive(Debug, Default, Clone)]
pub struct NoopCommandHandler;

impl RemoteCommandHandler for NoopCommandHandler {
    fn handle_command<'a>(
        &'a self,
        command: &'a CloudCommandView,
    ) -> BoxFuture<'a, CommandExecutionOutcome> {
        let cmd_type = command.command_type.clone();
        Box::pin(async move {
            CommandExecutionOutcome::succeeded(json!({
                "acknowledged": true,
                "command_type": cmd_type,
            }))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncCycleOutcome {
    SkippedNotEnrolled,
    Synced {
        commands_processed: usize,
        commands_failed: usize,
    },
    CommunicationFailed {
        reason: String,
    },
    Revoked {
        code: String,
        reason: String,
    },
}

#[derive(Clone)]
pub struct CloudSyncTask {
    local: LocalCloudService,
    client: CloudClient,
    snapshot_provider: Arc<dyn HeartbeatSnapshotProvider>,
    command_handler: Arc<dyn RemoteCommandHandler>,
}

impl CloudSyncTask {
    pub fn new(
        local: LocalCloudService,
        client: CloudClient,
        snapshot_provider: Arc<dyn HeartbeatSnapshotProvider>,
        command_handler: Arc<dyn RemoteCommandHandler>,
    ) -> Self {
        Self {
            local,
            client,
            snapshot_provider,
            command_handler,
        }
    }

    pub async fn sync_once(&self) -> SyncCycleOutcome {
        let creds = match self.local.active_credentials().await {
            Ok(Some(creds)) => creds,
            Ok(None) => return SyncCycleOutcome::SkippedNotEnrolled,
            Err(err) => {
                logs::error(
                    "tasks.cloud_sync",
                    &format!("Failed to load local cloud credentials: {err}"),
                );
                return SyncCycleOutcome::CommunicationFailed {
                    reason: err.to_string(),
                };
            }
        };

        let heartbeat = self.snapshot_provider.snapshot().await;
        let response = match self
            .client
            .send_heartbeat(
                &creds.cloud_base_url,
                &creds.engine_id,
                &creds.engine_token,
                &heartbeat,
            )
            .await
        {
            Ok(resp) => resp,
            Err(err) if err.is_revoked() => {
                let code = err.code_or_default().to_owned();
                let reason = err.to_string();
                logs::warning(
                    "tasks.cloud_sync",
                    &format!(
                        "Cloud disconnected engine '{}': code={code}",
                        creds.engine_id
                    ),
                );
                let _ = self
                    .local
                    .record_remote_revocation(&creds.engine_id, &code, &reason)
                    .await;
                return SyncCycleOutcome::Revoked { code, reason };
            }
            Err(err) if err.is_temporary_outage() => {
                let reason = err.to_string();
                logs::warning(
                    "tasks.cloud_sync",
                    &format!(
                        "Temporary cloud communication failure for engine '{}': {reason}",
                        creds.engine_id
                    ),
                );
                let _ = self
                    .local
                    .record_communication_failure(&creds.engine_id, "communication_failed", &reason)
                    .await;
                return SyncCycleOutcome::CommunicationFailed { reason };
            }
            Err(err) => {
                let reason = err.to_string();
                logs::warning(
                    "tasks.cloud_sync",
                    &format!(
                        "Cloud heartbeat error for engine '{}': {reason}",
                        creds.engine_id
                    ),
                );
                let _ = self
                    .local
                    .record_communication_failure(&creds.engine_id, err.code_or_default(), &reason)
                    .await;
                return SyncCycleOutcome::CommunicationFailed { reason };
            }
        };

        if let Err(err) = self.local.record_sync_success(&creds.engine_id).await {
            logs::error(
                "tasks.cloud_sync",
                &format!("Failed to record local sync success: {err}"),
            );
        }

        let mut processed = 0usize;
        let mut failed = 0usize;

        for cmd in &response.commands {
            let outcome = self.command_handler.handle_command(cmd).await;
            if !outcome.success {
                failed += 1;
            }
            let result_req = CommandResultRequest {
                status: if outcome.success {
                    "succeeded".to_owned()
                } else {
                    "failed".to_owned()
                },
                result: if outcome.result.is_null() {
                    None
                } else {
                    Some(outcome.result)
                },
                error_code: outcome.error_code,
                error_message: outcome.error_message,
            };

            match self
                .client
                .submit_command_result(
                    &creds.cloud_base_url,
                    &creds.engine_id,
                    &cmd.id,
                    &creds.engine_token,
                    &result_req,
                )
                .await
            {
                Ok(_) => {
                    processed += 1;
                }
                Err(err) if err.is_revoked() => {
                    let code = err.code_or_default().to_owned();
                    let reason = err.to_string();
                    let _ = self
                        .local
                        .record_remote_revocation(&creds.engine_id, &code, &reason)
                        .await;
                    return SyncCycleOutcome::Revoked { code, reason };
                }
                Err(err) if err.is_temporary_outage() => {
                    let reason = err.to_string();
                    let _ = self
                        .local
                        .record_communication_failure(
                            &creds.engine_id,
                            "communication_failed",
                            &reason,
                        )
                        .await;
                    return SyncCycleOutcome::CommunicationFailed { reason };
                }
                Err(err) => {
                    logs::warning(
                        "tasks.cloud_sync",
                        &format!("Failed to report result for command '{}': {err}", cmd.id),
                    );
                }
            }
        }

        SyncCycleOutcome::Synced {
            commands_processed: processed,
            commands_failed: failed,
        }
    }

    pub fn spawn(
        self: Arc<Self>,
        interval: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            logs::info("tasks.cloud_sync", "Background cloud sync task started");

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        let _ = self.sync_once().await;
                    }
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }

            logs::info("tasks.cloud_sync", "Background cloud sync task stopped");
        })
    }
}

const DEFAULT_SNAPSHOT_PAGE_SIZE: i64 = 200;
const MAX_SNAPSHOT_RUNS: usize = 5000;

#[derive(Clone)]
pub struct EngineSnapshotProvider {
    devices: DeviceService,
    queue: QueueService,
    flows: FlowService,
    engine_version: String,
    page_size: i64,
}

impl EngineSnapshotProvider {
    pub fn new(
        devices: DeviceService,
        queue: QueueService,
        engine_version: impl Into<String>,
    ) -> Self {
        let flows = FlowService::new(devices.db().clone());
        Self {
            devices,
            queue,
            flows,
            engine_version: engine_version.into(),
            page_size: DEFAULT_SNAPSHOT_PAGE_SIZE,
        }
    }

    pub fn with_page_size(mut self, page_size: i64) -> Self {
        self.page_size = page_size.clamp(1, 500);
        self
    }
}

impl HeartbeatSnapshotProvider for EngineSnapshotProvider {
    fn snapshot<'a>(&'a self) -> BoxFuture<'a, CloudHeartbeatRequest> {
        Box::pin(async move {
            let devices = self.devices.list_devices().await.unwrap_or_default();
            let groups = self.devices.list_device_groups().await.unwrap_or_default();
            let policy = self.devices.get_allocation_policy().await.ok();
            let capacity = self.devices.host_capacity().await.ok();
            let emulators = self.devices.list_emulators().await.ok();
            let queue_status = self.queue.get_queue_status().await.ok();

            let mut runs = Vec::new();
            let mut offset = 0i64;
            loop {
                let page = self
                    .queue
                    .list_runs(ListRunsQuery {
                        limit: Some(self.page_size),
                        offset: Some(offset),
                        ..Default::default()
                    })
                    .await
                    .unwrap_or_default();
                let count = page.len();
                runs.extend(page);
                if count < self.page_size as usize || runs.len() >= MAX_SNAPSHOT_RUNS {
                    break;
                }
                offset += count as i64;
            }

            let decisions = self
                .queue
                .list_decisions(ListDecisionsQuery {
                    limit: Some(500),
                    ..Default::default()
                })
                .await
                .unwrap_or_default();

            let active_devices = devices.iter().filter(|d| d.is_active).count() as i32;
            let online_devices = devices
                .iter()
                .filter(|d| d.is_active && d.state == "authorized")
                .count() as i32;

            let device_reports: Vec<CloudDeviceReport> = devices
                .into_iter()
                .map(|d| CloudDeviceReport {
                    device_id: d.id,
                    serial: d.serial,
                    display_name: d.display_name,
                    state: d.state,
                    is_active: d.is_active,
                    transport_summary: json!({
                        "platform": d.platform,
                        "is_emulator": d.is_emulator,
                        "transports": d.transports.len(),
                    }),
                    last_seen_at: d.last_seen_at,
                })
                .collect();

            let group_reports: Vec<CloudDeviceGroupReport> = groups
                .into_iter()
                .map(|g| CloudDeviceGroupReport {
                    group_id: g.id,
                    name: g.name,
                    description: g.description,
                    member_device_ids: g.member_device_ids,
                    is_active: g.is_active,
                })
                .collect();

            let mut run_reports = Vec::with_capacity(runs.len());
            for r in runs {
                let progress_val = self.queue.get_run_progress(&r.id).await.ok();
                let progress_percent = progress_val
                    .as_ref()
                    .map(|p| p.progress_percent as i32)
                    .unwrap_or(0);
                let progress = progress_val.and_then(|p| serde_json::to_value(p).ok());
                let steps = self.queue.get_run_steps(&r.id).await.ok().map(|items| {
                    items
                        .into_iter()
                        .filter_map(|item| serde_json::to_value(item).ok())
                        .collect()
                });
                let events = self.queue.get_run_events(&r.id).await.ok().map(|items| {
                    items
                        .into_iter()
                        .filter_map(|item| serde_json::to_value(item).ok())
                        .collect()
                });
                run_reports.push(CloudRunReport {
                    run_id: r.id,
                    flow_id: r.flow_id,
                    device_id: r.device_id,
                    status: r.status.as_str().to_owned(),
                    progress_percent,
                    summary: json!({
                        "priority": r.priority,
                        "device_group_id": r.device_group_id,
                        "pause_reason": r.pause_reason,
                    }),
                    progress,
                    steps,
                    events,
                    started_at: r.started_at,
                    finished_at: r.finished_at,
                });
            }

            let decision_reports: Vec<CloudDecisionReport> = decisions
                .into_iter()
                .map(|d| CloudDecisionReport {
                    decision_id: d.id,
                    run_id: d.run_id,
                    decision_type: d.decision_type,
                    prompt: d.question,
                    options: d
                        .options
                        .into_iter()
                        .filter_map(|o| serde_json::to_value(o).ok())
                        .collect(),
                    status: d.status,
                    selected_option: d.selected_option,
                    resolved_at: d.resolved_at,
                })
                .collect();

            let (queued_runs, running_runs, queue_paused) = match queue_status {
                Some(ref qs) => (
                    *qs.counts.get("queued").unwrap_or(&0) as i32,
                    *qs.counts.get("running").unwrap_or(&0) as i32,
                    Some(qs.control.is_stopped),
                ),
                None => (0, 0, None),
            };

            let host_capacity_json = capacity
                .as_ref()
                .and_then(|c| serde_json::to_value(c).ok())
                .unwrap_or(Value::Null);
            let emulators_json = emulators
                .as_ref()
                .and_then(|e| serde_json::to_value(e).ok())
                .unwrap_or(Value::Null);
            let queue_settings_json = queue_status
                .as_ref()
                .and_then(|q| serde_json::to_value(q).ok())
                .unwrap_or(Value::Null);

            let flows_catalog: Vec<Value> = self
                .flows
                .list_flows(None, None)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|f| serde_json::to_value(f).ok())
                .collect();
            let steps_catalog: Vec<Value> = self
                .flows
                .list_shared_steps(None, None)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|s| serde_json::to_value(s).ok())
                .collect();
            let screens_catalog: Vec<Value> = self
                .flows
                .recording()
                .list_screens(None)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|s| serde_json::to_value(s).ok())
                .collect();
            let transitions_catalog: Vec<Value> = self
                .flows
                .recording()
                .list_transitions(None, None)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|t| serde_json::to_value(t).ok())
                .collect();
            let observations_catalog: Vec<Value> = self
                .flows
                .recording()
                .list_observations(None, None, 200)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|o| serde_json::to_value(o).ok())
                .collect();
            let input_sets_catalog: Vec<Value> = self
                .queue
                .list_input_sets(ListInputSetsQuery::default())
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|i| serde_json::to_value(i).ok())
                .collect();

            let stats = capacity.map(|cap| CloudStatsReport {
                cpu_percent: cap.cpu_percent,
                memory_used_mb: cap.used_memory_mb,
                memory_total_mb: cap.total_memory_mb,
                active_devices,
                online_devices,
                queued_runs,
                running_runs,
                metrics: json!({
                    "cpu_cores": cap.cpu_cores,
                    "running_emulators": cap.running_emulators,
                    "source": cap.source,
                }),
            });

            let hostname = std::env::var("HOSTNAME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            CloudHeartbeatRequest {
                hostname,
                engine_version: Some(self.engine_version.clone()),
                capabilities: Some(json!({
                    "android_adb": true,
                    "queue_dispatcher": true,
                    "action_recording": true,
                })),
                queue_paused,
                allocation_policy: policy.and_then(|p| serde_json::to_value(p).ok()),
                devices: Some(device_reports),
                device_groups: Some(group_reports),
                runs: Some(run_reports),
                decisions: Some(decision_reports),
                stats,
                catalog: Some(CloudEngineCatalog {
                    emulators: emulators_json,
                    host_capacity: host_capacity_json,
                    queue_settings: queue_settings_json,
                    flows: flows_catalog,
                    steps: steps_catalog,
                    screens: screens_catalog,
                    transitions: transitions_catalog,
                    observations: observations_catalog,
                    input_sets: input_sets_catalog,
                }),
            }
        })
    }
}

#[derive(Clone)]
pub struct EngineRemoteCommandHandler {
    devices: DeviceService,
    queue: QueueService,
    flows: FlowService,
}

impl EngineRemoteCommandHandler {
    pub fn new(devices: DeviceService, queue: QueueService) -> Self {
        let flows = FlowService::new(devices.db().clone());
        Self {
            devices,
            queue,
            flows,
        }
    }
}

fn map_device_err(err: DeviceServiceError) -> CommandExecutionOutcome {
    let code = match &err {
        DeviceServiceError::NotFound(_) => "resource_not_found",
        DeviceServiceError::Conflict(_) => "resource_conflict",
        DeviceServiceError::BadRequest(_) => "invalid_request",
        DeviceServiceError::External(_) => "adapter_error",
        DeviceServiceError::Database(_) => "database_error",
    };
    CommandExecutionOutcome::failed(code, err.to_string())
}

fn map_queue_err(err: QueueError) -> CommandExecutionOutcome {
    CommandExecutionOutcome::failed(err.code(), err.to_string())
}

fn map_flow_err(err: FlowError) -> CommandExecutionOutcome {
    let code = match &err {
        FlowError::Validation(_) => "validation_error",
        FlowError::MissingRequiredInputs { .. } => "missing_required_inputs",
        FlowError::NotFound(_) => "resource_not_found",
        FlowError::Conflict(_) => "resource_conflict",
        FlowError::Planner(_) => "planner_error",
        FlowError::Recording(_) => "recording_error",
        FlowError::Database(_) => "database_error",
    };
    CommandExecutionOutcome::failed(code, err.to_string())
}

fn map_planner_err(err: PlannerError) -> CommandExecutionOutcome {
    let code = match &err {
        PlannerError::Validation(_) => "validation_error",
        PlannerError::NoRouteFound { .. } => "route_not_found_in_graph",
    };
    CommandExecutionOutcome::failed(code, err.to_string())
}

async fn clear_group_description_in_db(db: &DbPool, group_id: &str) -> Result<(), String> {
    match db {
        DbPool::Sqlite(pool) => {
            sqlx::query("UPDATE device_groups SET description = NULL WHERE id = ?")
                .bind(group_id)
                .execute(pool)
                .await
                .map_err(|err| err.to_string())?;
        }
        DbPool::Postgres(pool) => {
            sqlx::query("UPDATE device_groups SET description = NULL WHERE id = $1")
                .bind(group_id)
                .execute(pool)
                .await
                .map_err(|err| err.to_string())?;
        }
    }
    Ok(())
}

fn required_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, CommandExecutionOutcome> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CommandExecutionOutcome::failed(
                "invalid_command_payload",
                format!("Command payload is missing required string field '{key}'."),
            )
        })
}

impl RemoteCommandHandler for EngineRemoteCommandHandler {
    fn handle_command<'a>(
        &'a self,
        command: &'a CloudCommandView,
    ) -> BoxFuture<'a, CommandExecutionOutcome> {
        Box::pin(async move {
            let payload = &command.payload;
            let owner = Some(command.user_uuid_id.as_str());

            match command.command_type.as_str() {
                "update_allocation_policy" => {
                    let req: LocalUpdateAllocationPolicyRequest =
                        match serde_json::from_value(payload.clone()) {
                            Ok(req) => req,
                            Err(err) => {
                                return CommandExecutionOutcome::failed(
                                    "invalid_command_payload",
                                    format!("Invalid allocation policy payload: {err}"),
                                );
                            }
                        };
                    match self.devices.update_allocation_policy(&req, owner).await {
                        Ok(policy) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(policy).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "create_device_group" => {
                    let req: LocalCreateDeviceGroupRequest =
                        match serde_json::from_value(payload.clone()) {
                            Ok(req) => req,
                            Err(err) => {
                                return CommandExecutionOutcome::failed(
                                    "invalid_command_payload",
                                    format!("Invalid create_device_group payload: {err}"),
                                );
                            }
                        };
                    match self.devices.create_device_group(&req, owner).await {
                        Ok(group) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(group).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "update_device_group" => {
                    let group_id = match required_str(payload, "group_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: LocalUpdateDeviceGroupRequest =
                        match serde_json::from_value(payload.clone()) {
                            Ok(req) => req,
                            Err(err) => {
                                return CommandExecutionOutcome::failed(
                                    "invalid_command_payload",
                                    format!("Invalid update_device_group payload: {err}"),
                                );
                            }
                        };
                    match self.devices.update_device_group(group_id, &req).await {
                        Ok(mut group) => {
                            if payload.get("description") == Some(&Value::Null) {
                                if let Err(err) =
                                    clear_group_description_in_db(self.devices.db(), group_id).await
                                {
                                    return CommandExecutionOutcome::failed("database_error", err);
                                }
                                group.description = None;
                            }
                            CommandExecutionOutcome::succeeded(
                                serde_json::to_value(group).unwrap_or_else(|_| json!({})),
                            )
                        }
                        Err(err) => map_device_err(err),
                    }
                }
                "delete_device_group" => {
                    let group_id = match required_str(payload, "group_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self.devices.delete_device_group(group_id).await {
                        Ok(()) => CommandExecutionOutcome::succeeded(json!({
                            "group_id": group_id,
                            "deleted": true,
                        })),
                        Err(err) => map_device_err(err),
                    }
                }
                "add_device_group_member" => {
                    let group_id = match required_str(payload, "group_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let device_id = match required_str(payload, "device_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self.devices.add_group_member(group_id, device_id).await {
                        Ok(group) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(group).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "remove_device_group_member" => {
                    let group_id = match required_str(payload, "group_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let device_id = match required_str(payload, "device_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self.devices.remove_group_member(group_id, device_id).await {
                        Ok(group) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(group).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "discover_devices" => match self.devices.discover_devices(owner).await {
                    Ok(res) => CommandExecutionOutcome::succeeded(
                        serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                    ),
                    Err(err) => map_device_err(err),
                },
                "pair_wifi" => {
                    let req: WifiPairRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid pair_wifi payload: {err}"),
                            );
                        }
                    };
                    match self.devices.pair_wifi(&req).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "connect_wifi" => {
                    let req: WifiConnectRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid connect_wifi payload: {err}"),
                            );
                        }
                    };
                    match self.devices.connect_wifi(&req).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "confirm_device_identity" => {
                    let device_id = match required_str(payload, "device_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: ConfirmIdentityRequest = match serde_json::from_value(payload.clone())
                    {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid confirm_device_identity payload: {err}"),
                            );
                        }
                    };
                    match self.devices.confirm_identity(device_id, &req).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "execute_device_action" => {
                    let device_id = match required_str(payload, "device_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: DeviceActionRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid execute_device_action payload: {err}"),
                            );
                        }
                    };
                    match self
                        .devices
                        .execute_device_action_with_user(device_id, &req, owner)
                        .await
                    {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "start_emulator" => {
                    let avd = match required_str(payload, "avd") {
                        Ok(name) => name,
                        Err(outcome) => return outcome,
                    };
                    match self.devices.start_emulator(avd).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "stop_emulator" => {
                    let avd = match required_str(payload, "avd") {
                        Ok(name) => name,
                        Err(outcome) => return outcome,
                    };
                    match self.devices.stop_emulator(avd).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_device_err(err),
                    }
                }
                "create_flow" => {
                    let req: CreateFlowRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid create_flow payload: {err}"),
                            );
                        }
                    };
                    match self.flows.create_flow(&req).await {
                        Ok(flow) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(flow).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "update_flow" => {
                    let flow_id = match required_str(payload, "flow_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: UpdateFlowRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid update_flow payload: {err}"),
                            );
                        }
                    };
                    match self.flows.update_flow(flow_id, &req).await {
                        Ok(flow) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(flow).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "delete_flow" => {
                    let flow_id = match required_str(payload, "flow_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self.flows.delete_flow(flow_id).await {
                        Ok(()) => CommandExecutionOutcome::succeeded(json!({
                            "flow_id": flow_id,
                            "deleted": true,
                        })),
                        Err(err) => map_flow_err(err),
                    }
                }
                "execute_flow" => {
                    let flow_id = match required_str(payload, "flow_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: ExecuteFlowRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid execute_flow payload: {err}"),
                            );
                        }
                    };
                    let driver = ScriptedDeviceDriver::from_outcomes(req.step_simulations.clone());
                    match self.flows.execute_flow(flow_id, &req, &driver).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "plan_composed_flows" => {
                    let req: ComposeRunRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid plan_composed_flows payload: {err}"),
                            );
                        }
                    };
                    match self.flows.plan_composed_flows(&req).await {
                        Ok(plan) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(plan).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "execute_composed_flows" => {
                    let req: ComposeRunRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid execute_composed_flows payload: {err}"),
                            );
                        }
                    };
                    let driver = ScriptedDeviceDriver::from_outcomes(req.step_simulations.clone());
                    match self.flows.execute_composed_flows(&req, &driver).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "create_step" => {
                    let req: CreateSharedStepRequest = match serde_json::from_value(payload.clone())
                    {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid create_step payload: {err}"),
                            );
                        }
                    };
                    match self.flows.create_shared_step(&req).await {
                        Ok(step) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(step).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "delete_step" => {
                    let step_id = match required_str(payload, "step_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self.flows.delete_shared_step(step_id).await {
                        Ok(()) => CommandExecutionOutcome::succeeded(json!({
                            "step_id": step_id,
                            "deleted": true,
                        })),
                        Err(err) => map_flow_err(err),
                    }
                }
                "plan_route" => {
                    let req: RoutePlanRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid plan_route payload: {err}"),
                            );
                        }
                    };
                    match self.flows.plan_route(&req).await {
                        Ok(plan) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(plan).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "navigate_route" => {
                    let req: NavigateRouteRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid navigate_route payload: {err}"),
                            );
                        }
                    };
                    let driver = ScriptedDeviceDriver::from_outcomes(req.step_simulations.clone());
                    match self.flows.navigate_route(&req, &driver).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_flow_err(err),
                    }
                }
                "benchmark_routes" => {
                    let seed = payload.get("seed").and_then(Value::as_u64).unwrap_or(42);
                    let tasks: Vec<BenchmarkTaskSpec> = payload
                        .get("tasks")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    match run_planner_benchmark(&tasks, seed) {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_planner_err(err),
                    }
                }
                "submit_run" => {
                    let mut req: SubmitRunRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid submit_run payload: {err}"),
                            );
                        }
                    };
                    if req.trigger_source.is_none() {
                        req.trigger_source = Some("cloud".to_owned());
                    }
                    match self
                        .queue
                        .submit_run(req, Some(command.user_uuid_id.clone()))
                        .await
                    {
                        Ok(run) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(run).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "pause_run" => {
                    let run_id = match required_str(payload, "run_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: PauseRunRequest =
                        serde_json::from_value(payload.clone()).unwrap_or_default();
                    match self.queue.request_pause(run_id, req).await {
                        Ok(run) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(run).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "resume_run" => {
                    let run_id = match required_str(payload, "run_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: ResumeRunRequest =
                        serde_json::from_value(payload.clone()).unwrap_or_default();
                    match self.queue.resume_run(run_id, req).await {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "cancel_run" => {
                    let run_id = match required_str(payload, "run_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self
                        .queue
                        .cancel_run(run_id, Some("cloud_command".to_owned()))
                        .await
                    {
                        Ok(run) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(run).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "force_stop_run" => {
                    let run_id = match required_str(payload, "run_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self
                        .queue
                        .force_stop_run(run_id, Some("cloud_command".to_owned()))
                        .await
                    {
                        Ok(run) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(run).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "reprioritize_run" => {
                    let run_id = match required_str(payload, "run_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let Some(priority) = payload.get("priority").and_then(Value::as_i64) else {
                        return CommandExecutionOutcome::failed(
                            "invalid_command_payload",
                            "Command payload is missing integer field 'priority'.",
                        );
                    };
                    match self.queue.reprioritize_run(run_id, priority).await {
                        Ok(run) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(run).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "pause_for_sign_in" => {
                    let run_id = match required_str(payload, "run_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let reason = payload
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("sign_in_required");
                    let observed_screen = payload.get("observed_screen");
                    match self
                        .queue
                        .pause_for_sign_in(run_id, reason, observed_screen)
                        .await
                    {
                        Ok((run, notice)) => CommandExecutionOutcome::succeeded(json!({
                            "run": run,
                            "pause_notice": notice,
                        })),
                        Err(err) => map_queue_err(err),
                    }
                }
                "stop_queue" => {
                    match self
                        .queue
                        .stop_queue(
                            Some("cloud_command".to_owned()),
                            Some(command.user_uuid_id.clone()),
                        )
                        .await
                    {
                        Ok(ctrl) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(ctrl).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "resume_queue" => match self.queue.resume_queue().await {
                    Ok(ctrl) => CommandExecutionOutcome::succeeded(
                        serde_json::to_value(ctrl).unwrap_or_else(|_| json!({})),
                    ),
                    Err(err) => map_queue_err(err),
                },
                "update_queue_settings" => {
                    let req: UpdateQueueSettingsRequest =
                        match serde_json::from_value(payload.clone()) {
                            Ok(req) => req,
                            Err(err) => {
                                return CommandExecutionOutcome::failed(
                                    "invalid_command_payload",
                                    format!("Invalid update_queue_settings payload: {err}"),
                                );
                            }
                        };
                    match self
                        .queue
                        .update_queue_settings(req.default_decision_wait_seconds)
                        .await
                    {
                        Ok(ctrl) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(ctrl).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "create_input_set" => {
                    let req: CreateInputSetRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid create_input_set payload: {err}"),
                            );
                        }
                    };
                    match self
                        .queue
                        .create_input_set(req, Some(command.user_uuid_id.clone()))
                        .await
                    {
                        Ok(set) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(set).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "update_input_set" => {
                    let input_set_id = match required_str(payload, "input_set_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: UpdateInputSetRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid update_input_set payload: {err}"),
                            );
                        }
                    };
                    match self.queue.update_input_set(input_set_id, req).await {
                        Ok(set) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(set).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "delete_input_set" => {
                    let input_set_id = match required_str(payload, "input_set_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    match self.queue.delete_input_set(input_set_id).await {
                        Ok(()) => CommandExecutionOutcome::succeeded(json!({
                            "input_set_id": input_set_id,
                            "deleted": true,
                        })),
                        Err(err) => map_queue_err(err),
                    }
                }
                "submit_feedback" => {
                    let req: SubmitFeedbackRequest = match serde_json::from_value(payload.clone()) {
                        Ok(req) => req,
                        Err(err) => {
                            return CommandExecutionOutcome::failed(
                                "invalid_command_payload",
                                format!("Invalid submit_feedback payload: {err}"),
                            );
                        }
                    };
                    match self
                        .queue
                        .submit_feedback(req, Some(command.user_uuid_id.clone()))
                        .await
                    {
                        Ok(fb) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(fb).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                "answer_decision" => {
                    let run_id = match required_str(payload, "run_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let decision_id = match required_str(payload, "decision_id") {
                        Ok(id) => id,
                        Err(outcome) => return outcome,
                    };
                    let req: LocalAnswerDecisionRequest =
                        match serde_json::from_value(payload.clone()) {
                            Ok(req) => req,
                            Err(err) => {
                                return CommandExecutionOutcome::failed(
                                    "invalid_command_payload",
                                    format!("Invalid answer_decision payload: {err}"),
                                );
                            }
                        };
                    match self
                        .queue
                        .answer_decision(
                            run_id,
                            decision_id,
                            req,
                            Some(command.user_uuid_id.clone()),
                        )
                        .await
                    {
                        Ok(res) => CommandExecutionOutcome::succeeded(
                            serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                        ),
                        Err(err) => map_queue_err(err),
                    }
                }
                other => CommandExecutionOutcome::failed(
                    "unsupported_command",
                    format!("Unsupported cloud command type '{other}'."),
                ),
            }
        })
    }
}
