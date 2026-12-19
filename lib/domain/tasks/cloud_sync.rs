use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::core::logs;
use crate::dal::remote::CloudClient;
use crate::domain::models::{CloudCommandView, CloudHeartbeatRequest, CommandResultRequest};
use crate::domain::services::LocalCloudService;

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
