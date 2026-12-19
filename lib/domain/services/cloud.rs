use std::collections::HashSet;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, SqlitePool};
use thiserror::Error;
use uuid::Uuid;

use crate::core::logs::{self, Redactor};
use crate::core::response::ApiError;
use crate::core::settings::Settings;
use crate::core::utils::{now_utc_rfc3339, sha256_hex};
use crate::dal::DbPool;
use crate::dal::remote::{CloudClient, CloudClientError, normalize_cloud_base_url};
use crate::domain::models::{
    AllocationPolicyUpdateResponse, AnswerDecisionRequest, CloudCommandAcceptedResponse,
    CloudCommandView, CloudDecisionReport, CloudDeviceGroupReport, CloudDeviceReport,
    CloudEngineDecisionView, CloudEngineDeviceView, CloudEngineGroupView, CloudEngineRunView,
    CloudEngineStatsView, CloudEngineView, CloudHeartbeatRequest, CloudPauseRunRequest,
    CloudResumeRunRequest, CloudRunReport, CloudStatsReport, CommandResultRequest,
    CreateDeviceGroupRequest, CreateRunRequest, DEFAULT_CLOUD_BASE_URL, DecisionAnsweredResponse,
    DeleteEngineResponse, DeviceGroupDeleteResponse, DeviceGroupMutationResponse,
    EngineDisconnectRequest, EnrollEngineRequest, EnrollEngineResponse, HeartbeatResponseData,
    LocalCloudCredentials, LocalCloudDisconnectRequest, LocalCloudEnrollRequest,
    LocalCloudStatusView, QueueControlResponse, RunControlResponse, RunCreatedResponse,
    UpdateDeviceGroupRequest,
};

#[derive(Debug, Error)]
pub enum CloudServiceError {
    #[error("{text}")]
    Unauthorized { code: &'static str, text: String },

    #[error("{text}")]
    Forbidden { code: &'static str, text: String },

    #[error("{text}")]
    NotFound { code: &'static str, text: String },

    #[error("{text}")]
    Conflict { code: &'static str, text: String },

    #[error("{text}")]
    Validation { code: &'static str, text: String },

    #[error("{text}")]
    Remote {
        status: u16,
        code: String,
        text: String,
    },

    #[error("{text}")]
    Internal { text: String },
}

impl From<CloudServiceError> for ApiError {
    fn from(err: CloudServiceError) -> Self {
        match err {
            CloudServiceError::Unauthorized { code, text } => ApiError::unauthorized(code, text),
            CloudServiceError::Forbidden { code, text } => ApiError::forbidden(code, text),
            CloudServiceError::NotFound { code, text } => ApiError::not_found(code, text),
            CloudServiceError::Conflict { code, text } => ApiError::conflict(code, text),
            CloudServiceError::Validation { code, text } => {
                ApiError::unprocessable_entity(code, text)
            }
            CloudServiceError::Remote { status, code, text } => {
                let http_status = axum::http::StatusCode::from_u16(status)
                    .unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
                ApiError::new(http_status, code, text)
            }
            CloudServiceError::Internal { text } => ApiError::internal("internal_error", text),
        }
    }
}

#[derive(Debug, Clone)]
struct CloudEngineRecord {
    pub view: CloudEngineView,
    pub auth_token_hash: String,
}

#[derive(Debug, Clone)]
struct LocalEnrollmentRow {
    pub engine_id: String,
    pub engine_name: Option<String>,
    pub user_uuid_id: Option<String>,
    pub cloud_base_url: String,
    pub enrollment_status: String,
    pub communication_status: String,
    pub engine_token: Option<String>,
    pub disconnected_by: Option<String>,
    pub disconnected_at: Option<String>,
    pub last_heartbeat_at: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_error_code: Option<String>,
    pub last_error_text: Option<String>,
}

#[derive(Clone)]
pub struct CloudService {
    db: DbPool,
}

impl CloudService {
    pub fn new(db: DbPool) -> Self {
        Self { db }
    }

    pub async fn enroll_engine(
        &self,
        user_uuid_id: &str,
        req: EnrollEngineRequest,
    ) -> Result<EnrollEngineResponse, CloudServiceError> {
        let user_uuid_id = validate_non_empty(user_uuid_id, "user_uuid_id")?;
        let name = validate_non_empty(&req.name, "name")?;
        let engine_id = match req.engine_id {
            Some(ref raw) if !raw.trim().is_empty() => raw.trim().to_owned(),
            _ => Uuid::new_v4().to_string(),
        };

        if let Some(existing) = db::fetch_engine_record(&self.db, &engine_id).await?
            && existing.view.user_uuid_id != user_uuid_id
        {
            return Err(CloudServiceError::Forbidden {
                code: "engine_forbidden",
                text: "You do not own this engine.".to_owned(),
            });
        }

        let token = generate_engine_token();
        let token_hash = sha256_hex(token.as_bytes());
        let now = now_utc_rfc3339();
        let capabilities = normalize_json_object(req.capabilities.unwrap_or_else(|| json!({})));

        let view = db::upsert_enrolled_engine(
            &self.db,
            &engine_id,
            &user_uuid_id,
            &name,
            req.hostname
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            req.engine_version
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            &token_hash,
            &capabilities,
            &now,
        )
        .await?;

        Ok(EnrollEngineResponse {
            engine: view,
            engine_token: token,
            token_type: "Bearer".to_owned(),
        })
    }

    pub async fn list_engines(
        &self,
        user_uuid_id: &str,
    ) -> Result<Vec<CloudEngineView>, CloudServiceError> {
        let user_uuid_id = validate_non_empty(user_uuid_id, "user_uuid_id")?;
        db::list_engines_for_owner(&self.db, &user_uuid_id).await
    }

    pub async fn get_engine(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        Ok(record.view)
    }

    pub async fn delete_engine(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<DeleteEngineResponse, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::delete_engine(&self.db, &record.view.id).await?;
        Ok(DeleteEngineResponse {
            engine_id: record.view.id,
            deleted: true,
        })
    }

    pub async fn disconnect_engine_by_owner(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        let now = now_utc_rfc3339();
        db::mark_engine_disconnected(&self.db, &record.view.id, "cloud", &now).await
    }

    pub async fn get_engine_stats(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<CloudEngineStatsView, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::fetch_engine_stats(&self.db, &record.view).await
    }

    pub async fn list_engine_devices(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineDeviceView>, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::list_engine_devices(&self.db, &record.view.id).await
    }

    pub async fn update_allocation_policy(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        policy: Value,
    ) -> Result<AllocationPolicyUpdateResponse, CloudServiceError> {
        if !policy.is_object() {
            return Err(CloudServiceError::Validation {
                code: "validation_error",
                text: "Allocation policy payload must be a JSON object.".to_owned(),
            });
        }
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let now = now_utc_rfc3339();
        db::update_engine_allocation_policy(&self.db, &record.view.id, &policy, &now).await?;
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "update_allocation_policy",
            &policy,
            &now,
        )
        .await?;

        Ok(AllocationPolicyUpdateResponse {
            engine_id: record.view.id,
            allocation_policy: policy,
            command,
        })
    }

    pub async fn list_device_groups(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineGroupView>, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::list_device_groups(&self.db, &record.view.id).await
    }

    pub async fn create_device_group(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        req: CreateDeviceGroupRequest,
    ) -> Result<DeviceGroupMutationResponse, CloudServiceError> {
        let name = validate_non_empty(&req.name, "name")?;
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let group_id = match req.group_id {
            Some(ref raw) if !raw.trim().is_empty() => raw.trim().to_owned(),
            _ => Uuid::new_v4().to_string(),
        };
        let member_device_ids = dedupe_strings(req.member_device_ids.unwrap_or_default());
        let is_active = req.is_active.unwrap_or(true);
        let now = now_utc_rfc3339();

        let group = db::upsert_device_group(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            &group_id,
            &name,
            req.description.as_deref(),
            &member_device_ids,
            is_active,
            &now,
        )
        .await?;

        let payload = json!({
            "group_id": group.group_id,
            "name": group.name,
            "description": group.description,
            "member_device_ids": group.member_device_ids,
            "is_active": group.is_active,
        });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "create_device_group",
            &payload,
            &now,
        )
        .await?;

        Ok(DeviceGroupMutationResponse { group, command })
    }

    pub async fn update_device_group(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        group_id: &str,
        req: UpdateDeviceGroupRequest,
    ) -> Result<DeviceGroupMutationResponse, CloudServiceError> {
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let existing = db::fetch_device_group(&self.db, &record.view.id, group_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "device_group_not_found",
                text: format!("Device group '{group_id}' was not found."),
            })?;

        let name = match req.name {
            Some(ref raw) => validate_non_empty(raw, "name")?,
            None => existing.name.clone(),
        };
        let description: Option<String> = match req.description {
            None => existing.description,
            Some(None) => None,
            Some(Some(val)) => {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
        };
        let is_active = req.is_active.unwrap_or(existing.is_active);
        let now = now_utc_rfc3339();

        let group = db::upsert_device_group(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            &existing.group_id,
            &name,
            description.as_deref(),
            &existing.member_device_ids,
            is_active,
            &now,
        )
        .await?;

        let payload = json!({
            "group_id": group.group_id,
            "name": group.name,
            "description": group.description,
            "is_active": group.is_active,
        });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "update_device_group",
            &payload,
            &now,
        )
        .await?;

        Ok(DeviceGroupMutationResponse { group, command })
    }

    pub async fn delete_device_group(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        group_id: &str,
    ) -> Result<DeviceGroupDeleteResponse, CloudServiceError> {
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let deleted = db::delete_device_group(&self.db, &record.view.id, group_id).await?;
        if !deleted {
            return Err(CloudServiceError::NotFound {
                code: "device_group_not_found",
                text: format!("Device group '{group_id}' was not found."),
            });
        }
        let now = now_utc_rfc3339();
        let payload = json!({ "group_id": group_id });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "delete_device_group",
            &payload,
            &now,
        )
        .await?;

        Ok(DeviceGroupDeleteResponse {
            engine_id: record.view.id,
            group_id: group_id.to_owned(),
            deleted: true,
            command,
        })
    }

    pub async fn add_device_group_member(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        group_id: &str,
        device_id: &str,
    ) -> Result<DeviceGroupMutationResponse, CloudServiceError> {
        let device_id = validate_non_empty(device_id, "device_id")?;
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let existing = db::fetch_device_group(&self.db, &record.view.id, group_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "device_group_not_found",
                text: format!("Device group '{group_id}' was not found."),
            })?;

        let mut members = existing.member_device_ids.clone();
        if !members.contains(&device_id) {
            members.push(device_id.clone());
        }
        let now = now_utc_rfc3339();
        let group = db::upsert_device_group(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            &existing.group_id,
            &existing.name,
            existing.description.as_deref(),
            &members,
            existing.is_active,
            &now,
        )
        .await?;

        let payload = json!({
            "group_id": group.group_id,
            "device_id": device_id,
        });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "add_device_group_member",
            &payload,
            &now,
        )
        .await?;

        Ok(DeviceGroupMutationResponse { group, command })
    }

    pub async fn remove_device_group_member(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        group_id: &str,
        device_id: &str,
    ) -> Result<DeviceGroupMutationResponse, CloudServiceError> {
        let device_id = validate_non_empty(device_id, "device_id")?;
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let existing = db::fetch_device_group(&self.db, &record.view.id, group_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "device_group_not_found",
                text: format!("Device group '{group_id}' was not found."),
            })?;

        let members: Vec<String> = existing
            .member_device_ids
            .into_iter()
            .filter(|id| id != &device_id)
            .collect();
        let now = now_utc_rfc3339();
        let group = db::upsert_device_group(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            &existing.group_id,
            &existing.name,
            existing.description.as_deref(),
            &members,
            existing.is_active,
            &now,
        )
        .await?;

        let payload = json!({
            "group_id": group.group_id,
            "device_id": device_id,
        });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "remove_device_group_member",
            &payload,
            &now,
        )
        .await?;

        Ok(DeviceGroupMutationResponse { group, command })
    }

    pub async fn list_engine_runs(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineRunView>, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::list_engine_runs(&self.db, &record.view.id).await
    }

    pub async fn create_engine_run(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        req: CreateRunRequest,
    ) -> Result<RunCreatedResponse, CloudServiceError> {
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let run_id = match req.run_id {
            Some(ref raw) if !raw.trim().is_empty() => raw.trim().to_owned(),
            _ => Uuid::new_v4().to_string(),
        };
        let now = now_utc_rfc3339();
        let input_payload = req.input_payload.unwrap_or_else(|| json!({}));
        let summary = json!({
            "input_set_id": req.input_set_id,
            "device_group_id": req.device_group_id,
            "target_device_ids": req.target_device_ids,
            "target_group_ids": req.target_group_ids,
            "allocation_mode": req.allocation_mode,
            "priority": req.priority.unwrap_or(100),
            "input_payload": input_payload,
            "auto_continue_after_disconnect": req.auto_continue_after_disconnect,
            "account_check": req.account_check,
            "decision_wait_seconds": req.decision_wait_seconds,
            "current_state": "queued",
        });

        let run_report = CloudRunReport {
            run_id: run_id.clone(),
            flow_id: req.flow_id.clone(),
            device_id: req.device_id.clone(),
            status: "queued".to_owned(),
            progress_percent: 0,
            summary: summary.clone(),
            progress: None,
            steps: None,
            events: None,
            started_at: None,
            finished_at: None,
        };
        let run = db::upsert_engine_run(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            &run_report,
            &now,
        )
        .await?;

        let cmd_payload = json!({
            "run_id": run.run_id,
            "flow_id": req.flow_id,
            "input_set_id": req.input_set_id,
            "device_id": req.device_id,
            "device_group_id": req.device_group_id,
            "target_device_ids": req.target_device_ids,
            "target_group_ids": req.target_group_ids,
            "allocation_mode": req.allocation_mode,
            "priority": req.priority.unwrap_or(100),
            "input_payload": input_payload,
            "auto_continue_after_disconnect": req.auto_continue_after_disconnect,
            "account_check": req.account_check,
            "decision_wait_seconds": req.decision_wait_seconds,
        });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "submit_run",
            &cmd_payload,
            &now,
        )
        .await?;

        Ok(RunCreatedResponse { run, command })
    }

    pub async fn get_engine_run(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
    ) -> Result<CloudEngineRunView, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::fetch_engine_run(&self.db, &record.view.id, run_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "run_not_found",
                text: format!("Run '{run_id}' was not found on engine '{engine_id}'."),
            })
    }

    pub async fn control_engine_run(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
        command_type: &str,
    ) -> Result<RunControlResponse, CloudServiceError> {
        self.control_engine_run_with_payload(
            user_uuid_id,
            engine_id,
            run_id,
            command_type,
            json!({}),
        )
        .await
    }

    pub async fn pause_engine_run(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
        req: CloudPauseRunRequest,
    ) -> Result<RunControlResponse, CloudServiceError> {
        self.control_engine_run_with_payload(
            user_uuid_id,
            engine_id,
            run_id,
            "pause_run",
            json!({ "reason": req.reason }),
        )
        .await
    }

    pub async fn resume_engine_run(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
        req: CloudResumeRunRequest,
    ) -> Result<RunControlResponse, CloudServiceError> {
        self.control_engine_run_with_payload(
            user_uuid_id,
            engine_id,
            run_id,
            "resume_run",
            json!({
                "observed_screen": req.observed_screen,
                "observed_account_id": req.observed_account_id,
                "observed_handle": req.observed_handle,
                "acknowledge_unknown_outcome": req.acknowledge_unknown_outcome,
                "target_gone": req.target_gone,
            }),
        )
        .await
    }

    async fn control_engine_run_with_payload(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
        command_type: &str,
        extra_payload: Value,
    ) -> Result<RunControlResponse, CloudServiceError> {
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let exists = db::fetch_engine_run(&self.db, &record.view.id, run_id)
            .await?
            .is_some();
        if !exists {
            return Err(CloudServiceError::NotFound {
                code: "run_not_found",
                text: format!("Run '{run_id}' was not found on engine '{engine_id}'."),
            });
        }
        let now = now_utc_rfc3339();
        let mut payload = extra_payload.as_object().cloned().unwrap_or_default();
        payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            command_type,
            &Value::Object(payload),
            &now,
        )
        .await?;

        Ok(RunControlResponse {
            engine_id: record.view.id,
            run_id: run_id.to_owned(),
            command,
        })
    }

    pub async fn stop_engine_queue(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<QueueControlResponse, CloudServiceError> {
        self.set_queue_paused(user_uuid_id, engine_id, true, "stop_queue")
            .await
    }

    pub async fn resume_engine_queue(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<QueueControlResponse, CloudServiceError> {
        self.set_queue_paused(user_uuid_id, engine_id, false, "resume_queue")
            .await
    }

    async fn set_queue_paused(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        paused: bool,
        command_type: &str,
    ) -> Result<QueueControlResponse, CloudServiceError> {
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let now = now_utc_rfc3339();
        db::update_engine_queue_paused(&self.db, &record.view.id, paused, &now).await?;
        let payload = json!({ "queue_paused": paused });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            command_type,
            &payload,
            &now,
        )
        .await?;

        Ok(QueueControlResponse {
            engine_id: record.view.id,
            queue_paused: paused,
            command,
        })
    }

    pub async fn list_engine_decisions(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        status_filter: Option<&str>,
    ) -> Result<Vec<CloudEngineDecisionView>, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::list_engine_decisions(&self.db, &record.view.id, status_filter).await
    }

    pub async fn answer_decision(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
        decision_id: &str,
        req: AnswerDecisionRequest,
    ) -> Result<DecisionAnsweredResponse, CloudServiceError> {
        let selected_option = validate_non_empty(&req.selected_option, "selected_option")?;
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let existing = db::fetch_engine_decision(&self.db, &record.view.id, run_id, decision_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "decision_not_found",
                text: format!(
                    "Decision '{decision_id}' for run '{run_id}' was not found on engine '{engine_id}'."
                ),
            })?;

        if existing.status != "pending" {
            return Err(CloudServiceError::Conflict {
                code: "decision_already_resolved",
                text: format!("Decision '{decision_id}' is already '{}'.", existing.status),
            });
        }

        let now = now_utc_rfc3339();
        let decision = db::resolve_engine_decision(
            &self.db,
            &record.view.id,
            decision_id,
            &selected_option,
            &now,
        )
        .await?;

        let payload = json!({
            "run_id": run_id,
            "decision_id": decision_id,
            "selected_option": selected_option,
            "resolution_payload": req.resolution_payload,
            "answer_note": req.answer_note,
            "observed_screen": req.observed_screen,
            "target_gone": req.target_gone,
        });
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            "answer_decision",
            &payload,
            &now,
        )
        .await?;

        Ok(DecisionAnsweredResponse { decision, command })
    }

    pub async fn enqueue_engine_command(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        command_type: &str,
        payload: Value,
    ) -> Result<CloudCommandAcceptedResponse, CloudServiceError> {
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let now = now_utc_rfc3339();
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            command_type,
            &normalize_json_object(payload),
            &now,
        )
        .await?;
        Ok(CloudCommandAcceptedResponse {
            engine_id: record.view.id,
            command,
        })
    }

    pub async fn enqueue_run_command(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
        command_type: &str,
        extra_payload: Value,
    ) -> Result<CloudCommandAcceptedResponse, CloudServiceError> {
        let record = self
            .load_connected_owned_engine(user_uuid_id, engine_id)
            .await?;
        let exists = db::fetch_engine_run(&self.db, &record.view.id, run_id)
            .await?
            .is_some();
        if !exists {
            return Err(CloudServiceError::NotFound {
                code: "run_not_found",
                text: format!("Run '{run_id}' was not found on engine '{engine_id}'."),
            });
        }
        let now = now_utc_rfc3339();
        let mut payload = extra_payload.as_object().cloned().unwrap_or_default();
        payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
        let command = db::enqueue_command(
            &self.db,
            &record.view.id,
            &record.view.user_uuid_id,
            command_type,
            &Value::Object(payload),
            &now,
        )
        .await?;
        Ok(CloudCommandAcceptedResponse {
            engine_id: record.view.id,
            command,
        })
    }

    pub async fn get_engine_command(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        command_id: &str,
    ) -> Result<CloudCommandView, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        db::fetch_engine_command(&self.db, &record.view.id, command_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "command_not_found",
                text: format!("Command '{command_id}' was not found for engine '{engine_id}'."),
            })
    }

    pub async fn get_engine_catalog_value(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        key: &str,
    ) -> Result<Value, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        let catalog = db::fetch_engine_catalog(&self.db, &record.view.id).await?;
        Ok(catalog.get(key).cloned().unwrap_or(Value::Null))
    }

    pub async fn get_engine_catalog_list(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        key: &str,
    ) -> Result<Vec<Value>, CloudServiceError> {
        let value = self
            .get_engine_catalog_value(user_uuid_id, engine_id, key)
            .await?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    pub async fn get_engine_flow(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        flow_id: &str,
    ) -> Result<Value, CloudServiceError> {
        let flows = self
            .get_engine_catalog_list(user_uuid_id, engine_id, "flows")
            .await?;
        flows
            .into_iter()
            .find(|item| {
                item.get("id").and_then(Value::as_str) == Some(flow_id)
                    || item.get("slug").and_then(Value::as_str) == Some(flow_id)
            })
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "flow_not_found",
                text: format!("Flow '{flow_id}' was not found on engine '{engine_id}'."),
            })
    }

    pub async fn get_engine_run_progress(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Value, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        let (run, progress, _, _) =
            db::fetch_engine_run_projections(&self.db, &record.view.id, run_id)
                .await?
                .ok_or_else(|| CloudServiceError::NotFound {
                    code: "run_not_found",
                    text: format!("Run '{run_id}' was not found on engine '{engine_id}'."),
                })?;
        if progress.as_object().is_some_and(|obj| !obj.is_empty()) {
            Ok(progress)
        } else {
            Ok(json!({
                "run_id": run.run_id,
                "device_id": run.device_id,
                "status": run.status,
                "progress_percent": run.progress_percent,
                "summary": run.summary,
            }))
        }
    }

    pub async fn get_engine_run_steps(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Vec<Value>, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        let (_, _, steps, _) = db::fetch_engine_run_projections(&self.db, &record.view.id, run_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "run_not_found",
                text: format!("Run '{run_id}' was not found on engine '{engine_id}'."),
            })?;
        Ok(steps.as_array().cloned().unwrap_or_default())
    }

    pub async fn get_engine_run_events(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Vec<Value>, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        let (_, _, _, events) = db::fetch_engine_run_projections(&self.db, &record.view.id, run_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "run_not_found",
                text: format!("Run '{run_id}' was not found on engine '{engine_id}'."),
            })?;
        Ok(events.as_array().cloned().unwrap_or_default())
    }

    pub async fn ingest_heartbeat(
        &self,
        engine_id: &str,
        bearer_token: &str,
        req: CloudHeartbeatRequest,
    ) -> Result<HeartbeatResponseData, CloudServiceError> {
        let record = self
            .authenticate_engine_bearer(engine_id, bearer_token)
            .await?;
        let now = now_utc_rfc3339();

        db::apply_heartbeat_engine_update(&self.db, &record.view.id, &req, &now).await?;

        if let Some(devices) = req.devices.as_deref() {
            db::sync_engine_devices(
                &self.db,
                &record.view.id,
                &record.view.user_uuid_id,
                devices,
                &now,
            )
            .await?;
        }
        if let Some(groups) = req.device_groups.as_deref() {
            db::sync_engine_groups(
                &self.db,
                &record.view.id,
                &record.view.user_uuid_id,
                groups,
                &now,
            )
            .await?;
        }
        if let Some(runs) = req.runs.as_deref() {
            for run in runs {
                db::upsert_engine_run(
                    &self.db,
                    &record.view.id,
                    &record.view.user_uuid_id,
                    run,
                    &now,
                )
                .await?;
            }
        }
        if let Some(decisions) = req.decisions.as_deref() {
            for decision in decisions {
                db::upsert_engine_decision(
                    &self.db,
                    &record.view.id,
                    &record.view.user_uuid_id,
                    decision,
                    &now,
                )
                .await?;
            }
        }
        if let Some(stats) = req.stats.as_ref() {
            db::insert_engine_stats(
                &self.db,
                &record.view.id,
                &record.view.user_uuid_id,
                stats,
                &now,
            )
            .await?;
        }

        let commands = db::dequeue_pending_commands(&self.db, &record.view.id, &now).await?;

        Ok(HeartbeatResponseData {
            engine_id: record.view.id,
            status: "online".to_owned(),
            server_time: now,
            commands,
        })
    }

    pub async fn record_command_result(
        &self,
        engine_id: &str,
        command_id: &str,
        bearer_token: &str,
        req: CommandResultRequest,
    ) -> Result<CloudCommandView, CloudServiceError> {
        let record = self
            .authenticate_engine_bearer(engine_id, bearer_token)
            .await?;

        let status = req.status.trim().to_ascii_lowercase();
        if !matches!(status.as_str(), "succeeded" | "failed") {
            return Err(CloudServiceError::Validation {
                code: "validation_error",
                text: "Command result status must be 'succeeded' or 'failed'.".to_owned(),
            });
        }

        let now = now_utc_rfc3339();
        db::complete_command(
            &self.db,
            &record.view.id,
            command_id,
            &status,
            req.result.as_ref(),
            req.error_code.as_deref(),
            req.error_message.as_deref(),
            &now,
        )
        .await?
        .ok_or_else(|| CloudServiceError::NotFound {
            code: "command_not_found",
            text: format!("Command '{command_id}' was not found for engine '{engine_id}'."),
        })
    }

    pub async fn disconnect_engine_by_engine(
        &self,
        engine_id: &str,
        bearer_token: &str,
        _req: EngineDisconnectRequest,
    ) -> Result<CloudEngineView, CloudServiceError> {
        let record = self
            .authenticate_engine_bearer(engine_id, bearer_token)
            .await?;
        let now = now_utc_rfc3339();
        db::mark_engine_disconnected(&self.db, &record.view.id, "engine", &now).await
    }

    async fn load_owned_engine(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<CloudEngineRecord, CloudServiceError> {
        let user_uuid_id = validate_non_empty(user_uuid_id, "user_uuid_id")?;
        let engine_id = validate_non_empty(engine_id, "engine_id")?;
        let record = db::fetch_engine_record(&self.db, &engine_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "engine_not_found",
                text: format!("Engine '{engine_id}' was not found."),
            })?;

        if record.view.user_uuid_id != user_uuid_id {
            return Err(CloudServiceError::Forbidden {
                code: "engine_forbidden",
                text: "You do not own this engine.".to_owned(),
            });
        }
        Ok(record)
    }

    async fn load_connected_owned_engine(
        &self,
        user_uuid_id: &str,
        engine_id: &str,
    ) -> Result<CloudEngineRecord, CloudServiceError> {
        let record = self.load_owned_engine(user_uuid_id, engine_id).await?;
        if record.view.status == "disconnected" || record.view.disconnected_at.is_some() {
            return Err(CloudServiceError::Conflict {
                code: "engine_disconnected",
                text: "Engine is disconnected; re-enroll on the local engine host to resume cloud management.".to_owned(),
            });
        }
        Ok(record)
    }

    async fn authenticate_engine_bearer(
        &self,
        engine_id: &str,
        bearer_token: &str,
    ) -> Result<CloudEngineRecord, CloudServiceError> {
        let engine_id = validate_non_empty(engine_id, "engine_id")?;
        let token = bearer_token.trim();
        if token.is_empty() {
            return Err(CloudServiceError::Unauthorized {
                code: "unauthorized",
                text: "Engine bearer token is required.".to_owned(),
            });
        }

        let record = db::fetch_engine_record(&self.db, &engine_id)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "engine_not_found",
                text: format!("Engine '{engine_id}' was not found."),
            })?;

        if record.view.status == "disconnected"
            || record.view.disconnected_at.is_some()
            || record.auth_token_hash.is_empty()
        {
            return Err(CloudServiceError::Unauthorized {
                code: "engine_disconnected",
                text: "Engine is disconnected; re-enroll on the local engine host.".to_owned(),
            });
        }

        let presented_hash = sha256_hex(token.as_bytes());
        if !constant_time_eq(&presented_hash, &record.auth_token_hash) {
            return Err(CloudServiceError::Unauthorized {
                code: "invalid_engine_token",
                text: "Engine bearer token is invalid.".to_owned(),
            });
        }

        Ok(record)
    }
}

#[derive(Clone)]
pub struct LocalCloudService {
    db: DbPool,
    redactor: Redactor,
}

impl LocalCloudService {
    pub fn new(db: DbPool) -> Self {
        Self {
            db,
            redactor: Redactor::default(),
        }
    }

    pub async fn status(&self) -> Result<LocalCloudStatusView, CloudServiceError> {
        let row = db::fetch_local_enrollment(&self.db).await?;
        Ok(match row {
            Some(row) => row_to_status_view(row),
            None => LocalCloudStatusView {
                mode: "standalone".to_owned(),
                is_enrolled: false,
                is_connected: false,
                engine_id: None,
                engine_name: None,
                user_uuid_id: None,
                cloud_base_url: DEFAULT_CLOUD_BASE_URL.to_owned(),
                enrollment_status: "standalone".to_owned(),
                communication_status: "standalone".to_owned(),
                disconnected_by: None,
                disconnected_at: None,
                last_heartbeat_at: None,
                last_sync_at: None,
                last_error_code: None,
                last_error_text: None,
            },
        })
    }

    pub async fn active_credentials(
        &self,
    ) -> Result<Option<LocalCloudCredentials>, CloudServiceError> {
        let Some(row) = db::fetch_local_enrollment(&self.db).await? else {
            return Ok(None);
        };
        if row.enrollment_status != "enrolled" {
            return Ok(None);
        }
        let Some(engine_token) = row.engine_token.filter(|t| !t.trim().is_empty()) else {
            return Ok(None);
        };

        Ok(Some(LocalCloudCredentials {
            engine_id: row.engine_id,
            engine_name: row.engine_name,
            user_uuid_id: row.user_uuid_id,
            cloud_base_url: row.cloud_base_url,
            engine_token,
        }))
    }

    pub async fn enroll(
        &self,
        client: &CloudClient,
        req: LocalCloudEnrollRequest,
        caller_user_uuid: Option<&str>,
    ) -> Result<LocalCloudStatusView, CloudServiceError> {
        let raw_base = req
            .cloud_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_CLOUD_BASE_URL);
        let cloud_base_url =
            normalize_cloud_base_url(raw_base).map_err(|err| CloudServiceError::Validation {
                code: "invalid_cloud_url",
                text: err.to_string(),
            })?;

        let now = now_utc_rfc3339();
        let existing = db::fetch_local_enrollment(&self.db).await?;
        let resolved_user_uuid = req
            .user_uuid_id
            .as_deref()
            .or(caller_user_uuid)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| existing.as_ref().and_then(|r| r.user_uuid_id.clone()));

        if let Some(raw_token) = req
            .engine_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let engine_id = req
                .engine_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| existing.as_ref().map(|r| r.engine_id.clone()))
                .ok_or_else(|| CloudServiceError::Validation {
                    code: "validation_error",
                    text: "Field 'engine_id' is required when enrolling with a pre-issued engine_token.".to_owned(),
                })?;
            let engine_name = req
                .engine_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| existing.as_ref().and_then(|r| r.engine_name.clone()));

            let token_hash = sha256_hex(raw_token.as_bytes());
            let row = db::save_local_enrollment(
                &self.db,
                &engine_id,
                engine_name.as_deref(),
                resolved_user_uuid.as_deref(),
                &cloud_base_url,
                raw_token,
                &token_hash,
                "enrolled",
                "connected",
                &now,
            )
            .await?;
            return Ok(row_to_status_view(row));
        }

        let engine_name = req
            .engine_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| existing.as_ref().and_then(|r| r.engine_name.clone()))
            .unwrap_or_else(|| "AutoDroid Engine".to_owned());
        let preferred_engine_id = req
            .engine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| existing.as_ref().map(|r| r.engine_id.clone()));

        if resolved_user_uuid.is_none()
            && req
                .session_cookie
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            return Err(CloudServiceError::Validation {
                code: "validation_error",
                text: "Provide either 'engine_token' + 'engine_id', or 'user_uuid_id' / 'session_cookie' to enroll against cloud.".to_owned(),
            });
        }

        let enroll_req = EnrollEngineRequest {
            engine_id: preferred_engine_id,
            name: engine_name,
            hostname: req.hostname,
            engine_version: req.engine_version,
            capabilities: req.capabilities,
        };

        let enroll_resp = client
            .enroll_engine(
                &cloud_base_url,
                resolved_user_uuid.as_deref(),
                req.session_cookie.as_deref(),
                req.csrf_token.as_deref(),
                &enroll_req,
            )
            .await
            .map_err(map_client_error)?;

        let token_hash = sha256_hex(enroll_resp.engine_token.as_bytes());
        let row = db::save_local_enrollment(
            &self.db,
            &enroll_resp.engine.id,
            Some(&enroll_resp.engine.name),
            Some(&enroll_resp.engine.user_uuid_id),
            &cloud_base_url,
            &enroll_resp.engine_token,
            &token_hash,
            "enrolled",
            "connected",
            &now,
        )
        .await?;

        Ok(row_to_status_view(row))
    }

    pub async fn try_startup_enroll(
        &self,
        client: &CloudClient,
        settings: &Settings,
    ) -> Result<bool, CloudServiceError> {
        let Some(token) = settings
            .cloud_enrollment_token()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(false);
        };

        if db::fetch_local_enrollment(&self.db).await?.is_some() {
            return Ok(false);
        }

        let engine_id = std::env::var("AUTODROID_ENGINE_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let engine_name = std::env::var("HOSTNAME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "AutoDroid Engine".to_owned());

        let req = LocalCloudEnrollRequest {
            cloud_base_url: Some(settings.cloud_base_url.clone()),
            engine_id: Some(engine_id),
            engine_name: Some(engine_name),
            engine_token: Some(token.to_owned()),
            ..Default::default()
        };
        let status = self.enroll(client, req, None).await?;
        logs::info(
            "services.cloud",
            &format!(
                "Startup cloud enrollment configured for engine '{}' against '{}'",
                status.engine_id.as_deref().unwrap_or("unknown"),
                status.cloud_base_url
            ),
        );
        Ok(true)
    }

    pub async fn disconnect(
        &self,
        client: &CloudClient,
        req: LocalCloudDisconnectRequest,
    ) -> Result<LocalCloudStatusView, CloudServiceError> {
        let Some(existing) = db::fetch_local_enrollment(&self.db).await? else {
            return self.status().await;
        };

        if existing.enrollment_status == "enrolled"
            && let Some(ref token) = existing.engine_token
            && !token.trim().is_empty()
        {
            let disconnect_req = EngineDisconnectRequest {
                reason: req.reason.clone(),
            };
            let _ = client
                .notify_disconnect(
                    &existing.cloud_base_url,
                    &existing.engine_id,
                    token,
                    &disconnect_req,
                )
                .await;
        }

        let now = now_utc_rfc3339();
        let updated =
            db::mark_local_disconnected(&self.db, &existing.engine_id, "engine", None, None, &now)
                .await?;
        Ok(row_to_status_view(updated))
    }

    pub async fn record_sync_success(&self, engine_id: &str) -> Result<(), CloudServiceError> {
        let now = now_utc_rfc3339();
        db::mark_local_sync_success(&self.db, engine_id, &now).await
    }

    pub async fn record_communication_failure(
        &self,
        engine_id: &str,
        code: &str,
        text: &str,
    ) -> Result<(), CloudServiceError> {
        let now = now_utc_rfc3339();
        let clean_text = self.redactor.clean(text);
        db::mark_local_communication_failed(&self.db, engine_id, code, &clean_text, &now).await
    }

    pub async fn record_remote_revocation(
        &self,
        engine_id: &str,
        code: &str,
        text: &str,
    ) -> Result<(), CloudServiceError> {
        let now = now_utc_rfc3339();
        let clean_text = self.redactor.clean(text);
        let _ = db::mark_local_disconnected(
            &self.db,
            engine_id,
            "cloud",
            Some(code),
            Some(&clean_text),
            &now,
        )
        .await?;
        Ok(())
    }
}

fn map_client_error(err: CloudClientError) -> CloudServiceError {
    match err {
        CloudClientError::InvalidBaseUrl { .. } => CloudServiceError::Validation {
            code: "invalid_cloud_url",
            text: err.to_string(),
        },
        CloudClientError::Transport { .. } | CloudClientError::ServerUnavailable { .. } => {
            CloudServiceError::Remote {
                status: 503,
                code: "communication_failed".to_owned(),
                text: err.to_string(),
            }
        }
        CloudClientError::Revoked {
            status,
            code,
            message,
        } => CloudServiceError::Remote {
            status,
            code,
            text: message,
        },
        CloudClientError::Rejected {
            status,
            code,
            message,
        } => CloudServiceError::Remote {
            status,
            code: code.unwrap_or_else(|| "cloud_request_rejected".to_owned()),
            text: message,
        },
        CloudClientError::ClientInit { .. } | CloudClientError::InvalidResponse { .. } => {
            CloudServiceError::Internal {
                text: err.to_string(),
            }
        }
    }
}

fn row_to_status_view(row: LocalEnrollmentRow) -> LocalCloudStatusView {
    let is_enrolled = row.enrollment_status == "enrolled";
    let is_connected = is_enrolled && row.communication_status == "connected";
    let mode = if is_enrolled {
        "enrolled"
    } else if row.enrollment_status == "disconnected" {
        "disconnected"
    } else {
        "standalone"
    };

    LocalCloudStatusView {
        mode: mode.to_owned(),
        is_enrolled,
        is_connected,
        engine_id: Some(row.engine_id),
        engine_name: row.engine_name,
        user_uuid_id: row.user_uuid_id,
        cloud_base_url: row.cloud_base_url,
        enrollment_status: row.enrollment_status,
        communication_status: row.communication_status,
        disconnected_by: row.disconnected_by,
        disconnected_at: row.disconnected_at,
        last_heartbeat_at: row.last_heartbeat_at,
        last_sync_at: row.last_sync_at,
        last_error_code: row.last_error_code,
        last_error_text: row.last_error_text,
    }
}

fn validate_non_empty(value: &str, field: &str) -> Result<String, CloudServiceError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(CloudServiceError::Validation {
            code: "validation_error",
            text: format!("Field '{field}' must not be empty."),
        });
    }
    Ok(trimmed.to_owned())
}

fn normalize_json_object(value: Value) -> Value {
    if value.is_object() { value } else { json!({}) }
}

fn dedupe_strings(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn generate_engine_token() -> String {
    format!(
        "ad_eng_{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    if a_bytes.len() != b_bytes.len() || a_bytes.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a_bytes.iter().zip(b_bytes.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_pg_ts(raw: &str) -> Result<DateTime<Utc>, CloudServiceError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| CloudServiceError::Internal {
            text: format!("Invalid RFC 3339 timestamp '{raw}': {err}"),
        })
}

fn parse_opt_pg_ts(raw: Option<&str>) -> Result<Option<DateTime<Utc>>, CloudServiceError> {
    raw.map(parse_pg_ts).transpose()
}

fn format_pg_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn db_err(err: sqlx::Error) -> CloudServiceError {
    CloudServiceError::Internal {
        text: Redactor::default().clean(&err.to_string()),
    }
}

mod db {
    use super::*;

    pub(super) async fn fetch_engine_record(
        db: &DbPool,
        engine_id: &str,
    ) -> Result<Option<CloudEngineRecord>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::fetch_engine_record(pool, engine_id).await,
            DbPool::Postgres(pool) => pg::fetch_engine_record(pool, engine_id).await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upsert_enrolled_engine(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        name: &str,
        hostname: Option<&str>,
        engine_version: Option<&str>,
        auth_token_hash: &str,
        capabilities: &Value,
        now: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::upsert_enrolled_engine(
                    pool,
                    engine_id,
                    user_uuid_id,
                    name,
                    hostname,
                    engine_version,
                    auth_token_hash,
                    capabilities,
                    now,
                )
                .await
            }
            DbPool::Postgres(pool) => {
                pg::upsert_enrolled_engine(
                    pool,
                    engine_id,
                    user_uuid_id,
                    name,
                    hostname,
                    engine_version,
                    auth_token_hash,
                    capabilities,
                    now,
                )
                .await
            }
        }
    }

    pub(super) async fn list_engines_for_owner(
        db: &DbPool,
        user_uuid_id: &str,
    ) -> Result<Vec<CloudEngineView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::list_engines_for_owner(pool, user_uuid_id).await,
            DbPool::Postgres(pool) => pg::list_engines_for_owner(pool, user_uuid_id).await,
        }
    }

    pub(super) async fn delete_engine(
        db: &DbPool,
        engine_id: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::delete_engine(pool, engine_id).await,
            DbPool::Postgres(pool) => pg::delete_engine(pool, engine_id).await,
        }
    }

    pub(super) async fn mark_engine_disconnected(
        db: &DbPool,
        engine_id: &str,
        disconnected_by: &str,
        now: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::mark_engine_disconnected(pool, engine_id, disconnected_by, now).await
            }
            DbPool::Postgres(pool) => {
                pg::mark_engine_disconnected(pool, engine_id, disconnected_by, now).await
            }
        }
    }

    pub(super) async fn fetch_engine_stats(
        db: &DbPool,
        engine: &CloudEngineView,
    ) -> Result<CloudEngineStatsView, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::fetch_engine_stats(pool, engine).await,
            DbPool::Postgres(pool) => pg::fetch_engine_stats(pool, engine).await,
        }
    }

    pub(super) async fn list_engine_devices(
        db: &DbPool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineDeviceView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::list_engine_devices(pool, engine_id).await,
            DbPool::Postgres(pool) => pg::list_engine_devices(pool, engine_id).await,
        }
    }

    pub(super) async fn update_engine_allocation_policy(
        db: &DbPool,
        engine_id: &str,
        policy: &Value,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::update_engine_allocation_policy(pool, engine_id, policy, now).await
            }
            DbPool::Postgres(pool) => {
                pg::update_engine_allocation_policy(pool, engine_id, policy, now).await
            }
        }
    }

    pub(super) async fn update_engine_queue_paused(
        db: &DbPool,
        engine_id: &str,
        paused: bool,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::update_engine_queue_paused(pool, engine_id, paused, now).await
            }
            DbPool::Postgres(pool) => {
                pg::update_engine_queue_paused(pool, engine_id, paused, now).await
            }
        }
    }

    pub(super) async fn list_device_groups(
        db: &DbPool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineGroupView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::list_device_groups(pool, engine_id).await,
            DbPool::Postgres(pool) => pg::list_device_groups(pool, engine_id).await,
        }
    }

    pub(super) async fn fetch_device_group(
        db: &DbPool,
        engine_id: &str,
        group_id: &str,
    ) -> Result<Option<CloudEngineGroupView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::fetch_device_group(pool, engine_id, group_id).await,
            DbPool::Postgres(pool) => pg::fetch_device_group(pool, engine_id, group_id).await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upsert_device_group(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        group_id: &str,
        name: &str,
        description: Option<&str>,
        member_device_ids: &[String],
        is_active: bool,
        now: &str,
    ) -> Result<CloudEngineGroupView, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::upsert_device_group(
                    pool,
                    engine_id,
                    user_uuid_id,
                    group_id,
                    name,
                    description,
                    member_device_ids,
                    is_active,
                    now,
                )
                .await
            }
            DbPool::Postgres(pool) => {
                pg::upsert_device_group(
                    pool,
                    engine_id,
                    user_uuid_id,
                    group_id,
                    name,
                    description,
                    member_device_ids,
                    is_active,
                    now,
                )
                .await
            }
        }
    }

    pub(super) async fn delete_device_group(
        db: &DbPool,
        engine_id: &str,
        group_id: &str,
    ) -> Result<bool, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::delete_device_group(pool, engine_id, group_id).await,
            DbPool::Postgres(pool) => pg::delete_device_group(pool, engine_id, group_id).await,
        }
    }

    pub(super) async fn list_engine_runs(
        db: &DbPool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineRunView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::list_engine_runs(pool, engine_id).await,
            DbPool::Postgres(pool) => pg::list_engine_runs(pool, engine_id).await,
        }
    }

    pub(super) async fn fetch_engine_run(
        db: &DbPool,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Option<CloudEngineRunView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::fetch_engine_run(pool, engine_id, run_id).await,
            DbPool::Postgres(pool) => pg::fetch_engine_run(pool, engine_id, run_id).await,
        }
    }

    pub(super) async fn upsert_engine_run(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        run: &CloudRunReport,
        now: &str,
    ) -> Result<CloudEngineRunView, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::upsert_engine_run(pool, engine_id, user_uuid_id, run, now).await
            }
            DbPool::Postgres(pool) => {
                pg::upsert_engine_run(pool, engine_id, user_uuid_id, run, now).await
            }
        }
    }

    pub(super) async fn list_engine_decisions(
        db: &DbPool,
        engine_id: &str,
        status_filter: Option<&str>,
    ) -> Result<Vec<CloudEngineDecisionView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::list_engine_decisions(pool, engine_id, status_filter).await
            }
            DbPool::Postgres(pool) => {
                pg::list_engine_decisions(pool, engine_id, status_filter).await
            }
        }
    }

    pub(super) async fn fetch_engine_decision(
        db: &DbPool,
        engine_id: &str,
        run_id: &str,
        decision_id: &str,
    ) -> Result<Option<CloudEngineDecisionView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::fetch_engine_decision(pool, engine_id, run_id, decision_id).await
            }
            DbPool::Postgres(pool) => {
                pg::fetch_engine_decision(pool, engine_id, run_id, decision_id).await
            }
        }
    }

    pub(super) async fn upsert_engine_decision(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        decision: &CloudDecisionReport,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::upsert_engine_decision(pool, engine_id, user_uuid_id, decision, now).await
            }
            DbPool::Postgres(pool) => {
                pg::upsert_engine_decision(pool, engine_id, user_uuid_id, decision, now).await
            }
        }
    }

    pub(super) async fn resolve_engine_decision(
        db: &DbPool,
        engine_id: &str,
        decision_id: &str,
        selected_option: &str,
        now: &str,
    ) -> Result<CloudEngineDecisionView, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::resolve_engine_decision(pool, engine_id, decision_id, selected_option, now)
                    .await
            }
            DbPool::Postgres(pool) => {
                pg::resolve_engine_decision(pool, engine_id, decision_id, selected_option, now)
                    .await
            }
        }
    }

    pub(super) async fn enqueue_command(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        command_type: &str,
        payload: &Value,
        now: &str,
    ) -> Result<CloudCommandView, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::enqueue_command(pool, engine_id, user_uuid_id, command_type, payload, now)
                    .await
            }
            DbPool::Postgres(pool) => {
                pg::enqueue_command(pool, engine_id, user_uuid_id, command_type, payload, now).await
            }
        }
    }

    pub(super) async fn fetch_engine_command(
        db: &DbPool,
        engine_id: &str,
        command_id: &str,
    ) -> Result<Option<CloudCommandView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::fetch_engine_command(pool, engine_id, command_id).await,
            DbPool::Postgres(pool) => pg::fetch_engine_command(pool, engine_id, command_id).await,
        }
    }

    pub(super) async fn fetch_engine_catalog(
        db: &DbPool,
        engine_id: &str,
    ) -> Result<Value, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::fetch_engine_catalog(pool, engine_id).await,
            DbPool::Postgres(pool) => pg::fetch_engine_catalog(pool, engine_id).await,
        }
    }

    pub(super) async fn fetch_engine_run_projections(
        db: &DbPool,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Option<(CloudEngineRunView, Value, Value, Value)>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::fetch_engine_run_projections(pool, engine_id, run_id).await
            }
            DbPool::Postgres(pool) => {
                pg::fetch_engine_run_projections(pool, engine_id, run_id).await
            }
        }
    }

    pub(super) async fn dequeue_pending_commands(
        db: &DbPool,
        engine_id: &str,
        now: &str,
    ) -> Result<Vec<CloudCommandView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::dequeue_pending_commands(pool, engine_id, now).await,
            DbPool::Postgres(pool) => pg::dequeue_pending_commands(pool, engine_id, now).await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn complete_command(
        db: &DbPool,
        engine_id: &str,
        command_id: &str,
        status: &str,
        result: Option<&Value>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        now: &str,
    ) -> Result<Option<CloudCommandView>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::complete_command(
                    pool,
                    engine_id,
                    command_id,
                    status,
                    result,
                    error_code,
                    error_message,
                    now,
                )
                .await
            }
            DbPool::Postgres(pool) => {
                pg::complete_command(
                    pool,
                    engine_id,
                    command_id,
                    status,
                    result,
                    error_code,
                    error_message,
                    now,
                )
                .await
            }
        }
    }

    pub(super) async fn apply_heartbeat_engine_update(
        db: &DbPool,
        engine_id: &str,
        req: &CloudHeartbeatRequest,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::apply_heartbeat_engine_update(pool, engine_id, req, now).await
            }
            DbPool::Postgres(pool) => {
                pg::apply_heartbeat_engine_update(pool, engine_id, req, now).await
            }
        }
    }

    pub(super) async fn sync_engine_devices(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        devices: &[CloudDeviceReport],
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::sync_engine_devices(pool, engine_id, user_uuid_id, devices, now).await
            }
            DbPool::Postgres(pool) => {
                pg::sync_engine_devices(pool, engine_id, user_uuid_id, devices, now).await
            }
        }
    }

    pub(super) async fn sync_engine_groups(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        groups: &[CloudDeviceGroupReport],
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::sync_engine_groups(pool, engine_id, user_uuid_id, groups, now).await
            }
            DbPool::Postgres(pool) => {
                pg::sync_engine_groups(pool, engine_id, user_uuid_id, groups, now).await
            }
        }
    }

    pub(super) async fn insert_engine_stats(
        db: &DbPool,
        engine_id: &str,
        user_uuid_id: &str,
        stats: &CloudStatsReport,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::insert_engine_stats(pool, engine_id, user_uuid_id, stats, now).await
            }
            DbPool::Postgres(pool) => {
                pg::insert_engine_stats(pool, engine_id, user_uuid_id, stats, now).await
            }
        }
    }

    pub(super) async fn fetch_local_enrollment(
        db: &DbPool,
    ) -> Result<Option<LocalEnrollmentRow>, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::fetch_local_enrollment(pool).await,
            DbPool::Postgres(pool) => pg::fetch_local_enrollment(pool).await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn save_local_enrollment(
        db: &DbPool,
        engine_id: &str,
        engine_name: Option<&str>,
        user_uuid_id: Option<&str>,
        cloud_base_url: &str,
        engine_token: &str,
        token_hash: &str,
        enrollment_status: &str,
        communication_status: &str,
        now: &str,
    ) -> Result<LocalEnrollmentRow, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::save_local_enrollment(
                    pool,
                    engine_id,
                    engine_name,
                    user_uuid_id,
                    cloud_base_url,
                    engine_token,
                    token_hash,
                    enrollment_status,
                    communication_status,
                    now,
                )
                .await
            }
            DbPool::Postgres(pool) => {
                pg::save_local_enrollment(
                    pool,
                    engine_id,
                    engine_name,
                    user_uuid_id,
                    cloud_base_url,
                    engine_token,
                    token_hash,
                    enrollment_status,
                    communication_status,
                    now,
                )
                .await
            }
        }
    }

    pub(super) async fn mark_local_disconnected(
        db: &DbPool,
        engine_id: &str,
        disconnected_by: &str,
        error_code: Option<&str>,
        error_text: Option<&str>,
        now: &str,
    ) -> Result<LocalEnrollmentRow, CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::mark_local_disconnected(
                    pool,
                    engine_id,
                    disconnected_by,
                    error_code,
                    error_text,
                    now,
                )
                .await
            }
            DbPool::Postgres(pool) => {
                pg::mark_local_disconnected(
                    pool,
                    engine_id,
                    disconnected_by,
                    error_code,
                    error_text,
                    now,
                )
                .await
            }
        }
    }

    pub(super) async fn mark_local_sync_success(
        db: &DbPool,
        engine_id: &str,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => sqlite::mark_local_sync_success(pool, engine_id, now).await,
            DbPool::Postgres(pool) => pg::mark_local_sync_success(pool, engine_id, now).await,
        }
    }

    pub(super) async fn mark_local_communication_failed(
        db: &DbPool,
        engine_id: &str,
        code: &str,
        text: &str,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        match db {
            DbPool::Sqlite(pool) => {
                sqlite::mark_local_communication_failed(pool, engine_id, code, text, now).await
            }
            DbPool::Postgres(pool) => {
                pg::mark_local_communication_failed(pool, engine_id, code, text, now).await
            }
        }
    }
}

mod sqlite {
    use super::*;

    fn parse_json(raw: &str) -> Value {
        serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
    }

    fn parse_string_vec(raw: &str) -> Vec<String> {
        serde_json::from_str(raw).unwrap_or_default()
    }

    fn parse_value_vec(raw: &str) -> Vec<Value> {
        serde_json::from_str(raw).unwrap_or_default()
    }

    fn map_engine_record(row: &sqlx::sqlite::SqliteRow) -> CloudEngineRecord {
        let caps: String = row.get("capabilities_json");
        let policy: String = row.get("allocation_policy_json");
        let queue_paused: i64 = row.get("queue_paused");
        CloudEngineRecord {
            view: CloudEngineView {
                id: row.get("id"),
                user_uuid_id: row.get("user_uuid_id"),
                name: row.get("name"),
                hostname: row.get("hostname"),
                engine_version: row.get("engine_version"),
                status: row.get("status"),
                capabilities: parse_json(&caps),
                allocation_policy: parse_json(&policy),
                queue_paused: queue_paused != 0,
                last_heartbeat_at: row.get("last_heartbeat_at"),
                enrolled_at: row.get("enrolled_at"),
                disconnected_by: row.get("disconnected_by"),
                disconnected_at: row.get("disconnected_at"),
                last_error_code: row.get("last_error_code"),
                last_error_text: row.get("last_error_text"),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
            },
            auth_token_hash: row.get("auth_token_hash"),
        }
    }

    fn map_group_row(row: &sqlx::sqlite::SqliteRow) -> CloudEngineGroupView {
        let members_raw: String = row.get("member_device_ids_json");
        let is_active: i64 = row.get("is_active");
        CloudEngineGroupView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            group_id: row.get("group_id"),
            name: row.get("name"),
            description: row.get("description"),
            member_device_ids: parse_string_vec(&members_raw),
            is_active: is_active != 0,
            updated_at: row.get("updated_at"),
        }
    }

    fn map_run_row(row: &sqlx::sqlite::SqliteRow) -> CloudEngineRunView {
        let summary_raw: String = row.get("summary_json");
        CloudEngineRunView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            run_id: row.get("run_id"),
            flow_id: row.get("flow_id"),
            device_id: row.get("device_id"),
            status: row.get("status"),
            progress_percent: row.get("progress_percent"),
            summary: parse_json(&summary_raw),
            started_at: row.get("started_at"),
            finished_at: row.get("finished_at"),
            updated_at: row.get("updated_at"),
        }
    }

    fn map_decision_row(row: &sqlx::sqlite::SqliteRow) -> CloudEngineDecisionView {
        let options_raw: String = row.get("options_json");
        CloudEngineDecisionView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            decision_id: row.get("decision_id"),
            run_id: row.get("run_id"),
            decision_type: row.get("decision_type"),
            prompt: row.get("prompt"),
            options: parse_value_vec(&options_raw),
            status: row.get("status"),
            selected_option: row.get("selected_option"),
            resolved_at: row.get("resolved_at"),
            updated_at: row.get("updated_at"),
        }
    }

    fn map_command_row(row: &sqlx::sqlite::SqliteRow) -> CloudCommandView {
        let payload_raw: String = row.get("payload_json");
        let result_raw: Option<String> = row.get("result_json");
        CloudCommandView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            command_type: row.get("command_type"),
            payload: parse_json(&payload_raw),
            status: row.get("status"),
            result: result_raw.as_deref().map(parse_json),
            error_code: row.get("error_code"),
            error_message: row.get("error_message"),
            dispatched_at: row.get("dispatched_at"),
            completed_at: row.get("completed_at"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        }
    }

    fn map_local_row(row: &sqlx::sqlite::SqliteRow) -> LocalEnrollmentRow {
        LocalEnrollmentRow {
            engine_id: row.get("engine_id"),
            engine_name: row.get("engine_name"),
            user_uuid_id: row.get("user_uuid_id"),
            cloud_base_url: row.get("cloud_base_url"),
            enrollment_status: row.get("enrollment_status"),
            communication_status: row.get("communication_status"),
            engine_token: row.get("engine_token"),
            disconnected_by: row.get("disconnected_by"),
            disconnected_at: row.get("disconnected_at"),
            last_heartbeat_at: row.get("last_heartbeat_at"),
            last_sync_at: row.get("last_sync_at"),
            last_error_code: row.get("last_error_code"),
            last_error_text: row.get("last_error_text"),
        }
    }

    const ENGINE_SELECT: &str = "SELECT id, user_uuid_id, name, hostname, engine_version, status, auth_token_hash, capabilities_json, allocation_policy_json, queue_paused, last_heartbeat_at, enrolled_at, disconnected_by, disconnected_at, last_error_code, last_error_text, created_at, updated_at FROM cloud_engines";

    pub(super) async fn fetch_engine_record(
        pool: &SqlitePool,
        engine_id: &str,
    ) -> Result<Option<CloudEngineRecord>, CloudServiceError> {
        let sql = format!("{ENGINE_SELECT} WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(engine_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
        Ok(row.as_ref().map(map_engine_record))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upsert_enrolled_engine(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        name: &str,
        hostname: Option<&str>,
        engine_version: Option<&str>,
        auth_token_hash: &str,
        capabilities: &Value,
        now: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        let caps_str = capabilities.to_string();
        sqlx::query(
            "INSERT INTO cloud_engines (
                id, user_uuid_id, name, hostname, engine_version, status, auth_token_hash,
                capabilities_json, allocation_policy_json, queue_paused, enrolled_at,
                disconnected_by, disconnected_at, last_error_code, last_error_text,
                created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, 'enrolled', ?, ?, '{}', 0, ?, NULL, NULL, NULL, NULL, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                hostname = COALESCE(excluded.hostname, cloud_engines.hostname),
                engine_version = COALESCE(excluded.engine_version, cloud_engines.engine_version),
                status = 'enrolled',
                auth_token_hash = excluded.auth_token_hash,
                capabilities_json = excluded.capabilities_json,
                enrolled_at = excluded.enrolled_at,
                disconnected_by = NULL,
                disconnected_at = NULL,
                last_error_code = NULL,
                last_error_text = NULL,
                updated_at = excluded.updated_at",
        )
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(name)
        .bind(hostname)
        .bind(engine_version)
        .bind(auth_token_hash)
        .bind(caps_str)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .map_err(db_err)?;

        let rec = fetch_engine_record(pool, engine_id).await?.ok_or_else(|| {
            CloudServiceError::Internal {
                text: "Enrolled engine vanished after insert.".to_owned(),
            }
        })?;
        Ok(rec.view)
    }

    pub(super) async fn list_engines_for_owner(
        pool: &SqlitePool,
        user_uuid_id: &str,
    ) -> Result<Vec<CloudEngineView>, CloudServiceError> {
        let sql = format!("{ENGINE_SELECT} WHERE user_uuid_id = ? ORDER BY created_at DESC");
        let rows = sqlx::query(&sql)
            .bind(user_uuid_id)
            .fetch_all(pool)
            .await
            .map_err(db_err)?;
        Ok(rows.iter().map(|r| map_engine_record(r).view).collect())
    }

    pub(super) async fn delete_engine(
        pool: &SqlitePool,
        engine_id: &str,
    ) -> Result<(), CloudServiceError> {
        sqlx::query("DELETE FROM cloud_engines WHERE id = ?")
            .bind(engine_id)
            .execute(pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn mark_engine_disconnected(
        pool: &SqlitePool,
        engine_id: &str,
        disconnected_by: &str,
        now: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        let mut tx = pool.begin().await.map_err(db_err)?;
        sqlx::query(
            "UPDATE cloud_engines
             SET status = 'disconnected',
                 auth_token_hash = '',
                 disconnected_by = ?,
                 disconnected_at = ?,
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(disconnected_by)
        .bind(now)
        .bind(now)
        .bind(engine_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        sqlx::query(
            "UPDATE cloud_commands
             SET status = 'cancelled',
                 error_code = 'engine_disconnected',
                 error_message = 'Engine disconnected before command completion.',
                 completed_at = ?,
                 updated_at = ?
             WHERE engine_id = ? AND status IN ('queued', 'dispatched')",
        )
        .bind(now)
        .bind(now)
        .bind(engine_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;

        let rec = fetch_engine_record(pool, engine_id).await?.ok_or_else(|| {
            CloudServiceError::NotFound {
                code: "engine_not_found",
                text: format!("Engine '{engine_id}' was not found."),
            }
        })?;
        Ok(rec.view)
    }

    pub(super) async fn fetch_engine_stats(
        pool: &SqlitePool,
        engine: &CloudEngineView,
    ) -> Result<CloudEngineStatsView, CloudServiceError> {
        let latest = sqlx::query(
            "SELECT cpu_percent, memory_used_mb, memory_total_mb, active_devices, online_devices, queued_runs, running_runs, metrics_json, captured_at
             FROM cloud_engine_stats
             WHERE engine_id = ?
             ORDER BY captured_at DESC
             LIMIT 1",
        )
        .bind(&engine.id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;

        let total_devices: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cloud_engine_devices WHERE engine_id = ?")
                .bind(&engine.id)
                .fetch_one(pool)
                .await
                .map_err(db_err)?;

        let pending_decisions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM cloud_engine_decisions WHERE engine_id = ? AND status = 'pending'",
        )
        .bind(&engine.id)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;

        if let Some(row) = latest {
            let metrics_raw: String = row.get("metrics_json");
            Ok(CloudEngineStatsView {
                engine_id: engine.id.clone(),
                user_uuid_id: engine.user_uuid_id.clone(),
                engine_status: engine.status.clone(),
                queue_paused: engine.queue_paused,
                cpu_percent: row.get("cpu_percent"),
                memory_used_mb: row.get("memory_used_mb"),
                memory_total_mb: row.get("memory_total_mb"),
                active_devices: row.get("active_devices"),
                online_devices: row.get("online_devices"),
                total_devices,
                queued_runs: row.get("queued_runs"),
                running_runs: row.get("running_runs"),
                pending_decisions,
                metrics: parse_json(&metrics_raw),
                captured_at: Some(row.get("captured_at")),
            })
        } else {
            Ok(CloudEngineStatsView {
                engine_id: engine.id.clone(),
                user_uuid_id: engine.user_uuid_id.clone(),
                engine_status: engine.status.clone(),
                queue_paused: engine.queue_paused,
                cpu_percent: 0.0,
                memory_used_mb: 0,
                memory_total_mb: 0,
                active_devices: 0,
                online_devices: 0,
                total_devices,
                queued_runs: 0,
                running_runs: 0,
                pending_decisions,
                metrics: json!({}),
                captured_at: None,
            })
        }
    }

    pub(super) async fn list_engine_devices(
        pool: &SqlitePool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineDeviceView>, CloudServiceError> {
        let rows = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, device_id, serial, display_name, state, is_active, transport_summary_json, last_seen_at, updated_at
             FROM cloud_engine_devices
             WHERE engine_id = ?
             ORDER BY display_name ASC, serial ASC",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;

        Ok(rows
            .iter()
            .map(|row| {
                let is_active: i64 = row.get("is_active");
                let transport_raw: String = row.get("transport_summary_json");
                CloudEngineDeviceView {
                    id: row.get("id"),
                    engine_id: row.get("engine_id"),
                    user_uuid_id: row.get("user_uuid_id"),
                    device_id: row.get("device_id"),
                    serial: row.get("serial"),
                    display_name: row.get("display_name"),
                    state: row.get("state"),
                    is_active: is_active != 0,
                    transport_summary: parse_json(&transport_raw),
                    last_seen_at: row.get("last_seen_at"),
                    updated_at: row.get("updated_at"),
                }
            })
            .collect())
    }

    pub(super) async fn update_engine_allocation_policy(
        pool: &SqlitePool,
        engine_id: &str,
        policy: &Value,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        sqlx::query(
            "UPDATE cloud_engines SET allocation_policy_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(policy.to_string())
        .bind(now)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn update_engine_queue_paused(
        pool: &SqlitePool,
        engine_id: &str,
        paused: bool,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        sqlx::query("UPDATE cloud_engines SET queue_paused = ?, updated_at = ? WHERE id = ?")
            .bind(if paused { 1 } else { 0 })
            .bind(now)
            .bind(engine_id)
            .execute(pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn list_device_groups(
        pool: &SqlitePool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineGroupView>, CloudServiceError> {
        let rows = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
             FROM cloud_engine_groups
             WHERE engine_id = ?
             ORDER BY name ASC",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;
        Ok(rows.iter().map(map_group_row).collect())
    }

    pub(super) async fn fetch_device_group(
        pool: &SqlitePool,
        engine_id: &str,
        group_id: &str,
    ) -> Result<Option<CloudEngineGroupView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
             FROM cloud_engine_groups
             WHERE engine_id = ? AND group_id = ?",
        )
        .bind(engine_id)
        .bind(group_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_group_row))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upsert_device_group(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        group_id: &str,
        name: &str,
        description: Option<&str>,
        member_device_ids: &[String],
        is_active: bool,
        now: &str,
    ) -> Result<CloudEngineGroupView, CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let members_json =
            serde_json::to_string(member_device_ids).unwrap_or_else(|_| "[]".to_owned());
        sqlx::query(
            "INSERT INTO cloud_engine_groups (
                id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(engine_id, group_id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                member_device_ids_json = excluded.member_device_ids_json,
                is_active = excluded.is_active,
                updated_at = excluded.updated_at",
        )
        .bind(&id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(group_id)
        .bind(name)
        .bind(description)
        .bind(members_json)
        .bind(if is_active { 1 } else { 0 })
        .bind(now)
        .execute(pool)
        .await
        .map_err(db_err)?;

        fetch_device_group(pool, engine_id, group_id)
            .await?
            .ok_or_else(|| CloudServiceError::Internal {
                text: "Device group vanished after upsert.".to_owned(),
            })
    }

    pub(super) async fn delete_device_group(
        pool: &SqlitePool,
        engine_id: &str,
        group_id: &str,
    ) -> Result<bool, CloudServiceError> {
        let res =
            sqlx::query("DELETE FROM cloud_engine_groups WHERE engine_id = ? AND group_id = ?")
                .bind(engine_id)
                .bind(group_id)
                .execute(pool)
                .await
                .map_err(db_err)?;
        Ok(res.rows_affected() > 0)
    }

    pub(super) async fn list_engine_runs(
        pool: &SqlitePool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineRunView>, CloudServiceError> {
        let rows = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, started_at, finished_at, updated_at
             FROM cloud_engine_runs
             WHERE engine_id = ?
             ORDER BY updated_at DESC",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;
        Ok(rows.iter().map(map_run_row).collect())
    }

    pub(super) async fn fetch_engine_run(
        pool: &SqlitePool,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Option<CloudEngineRunView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, started_at, finished_at, updated_at
             FROM cloud_engine_runs
             WHERE engine_id = ? AND run_id = ?",
        )
        .bind(engine_id)
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_run_row))
    }

    pub(super) async fn fetch_engine_run_projections(
        pool: &SqlitePool,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Option<(CloudEngineRunView, Value, Value, Value)>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, progress_json, steps_json, events_json, started_at, finished_at, updated_at
             FROM cloud_engine_runs
             WHERE engine_id = ? AND run_id = ?",
        )
        .bind(engine_id)
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(|r| {
            let progress_raw: String = r.get("progress_json");
            let steps_raw: String = r.get("steps_json");
            let events_raw: String = r.get("events_json");
            let steps = serde_json::from_str(&steps_raw).unwrap_or_else(|_| json!([]));
            let events = serde_json::from_str(&events_raw).unwrap_or_else(|_| json!([]));
            (map_run_row(r), parse_json(&progress_raw), steps, events)
        }))
    }

    pub(super) async fn upsert_engine_run(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        run: &CloudRunReport,
        now: &str,
    ) -> Result<CloudEngineRunView, CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let progress_json = run
            .progress
            .as_ref()
            .map(|v| normalize_json_object(v.clone()).to_string());
        let steps_json = run
            .steps
            .as_ref()
            .map(|v| Value::Array(v.clone()).to_string());
        let events_json = run
            .events
            .as_ref()
            .map(|v| Value::Array(v.clone()).to_string());

        sqlx::query(
            "INSERT INTO cloud_engine_runs (
                id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, progress_json, steps_json, events_json, started_at, finished_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, COALESCE(?, '{}'), COALESCE(?, '[]'), COALESCE(?, '[]'), ?, ?, ?)
             ON CONFLICT(engine_id, run_id) DO UPDATE SET
                flow_id = COALESCE(excluded.flow_id, cloud_engine_runs.flow_id),
                device_id = COALESCE(excluded.device_id, cloud_engine_runs.device_id),
                status = excluded.status,
                progress_percent = excluded.progress_percent,
                summary_json = excluded.summary_json,
                progress_json = COALESCE(?, cloud_engine_runs.progress_json),
                steps_json = COALESCE(?, cloud_engine_runs.steps_json),
                events_json = COALESCE(?, cloud_engine_runs.events_json),
                started_at = COALESCE(excluded.started_at, cloud_engine_runs.started_at),
                finished_at = COALESCE(excluded.finished_at, cloud_engine_runs.finished_at),
                updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(&run.run_id)
        .bind(&run.flow_id)
        .bind(&run.device_id)
        .bind(&run.status)
        .bind(run.progress_percent)
        .bind(normalize_json_object(run.summary.clone()).to_string())
        .bind(&progress_json)
        .bind(&steps_json)
        .bind(&events_json)
        .bind(&run.started_at)
        .bind(&run.finished_at)
        .bind(now)
        .bind(&progress_json)
        .bind(&steps_json)
        .bind(&events_json)
        .execute(pool)
        .await
        .map_err(db_err)?;

        fetch_engine_run(pool, engine_id, &run.run_id)
            .await?
            .ok_or_else(|| CloudServiceError::Internal {
                text: "Run vanished after upsert.".to_owned(),
            })
    }

    pub(super) async fn list_engine_decisions(
        pool: &SqlitePool,
        engine_id: &str,
        status_filter: Option<&str>,
    ) -> Result<Vec<CloudEngineDecisionView>, CloudServiceError> {
        let rows = if let Some(status) = status_filter.map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query(
                "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
                 FROM cloud_engine_decisions
                 WHERE engine_id = ? AND status = ?
                 ORDER BY updated_at DESC",
            )
            .bind(engine_id)
            .bind(status)
            .fetch_all(pool)
            .await
            .map_err(db_err)?
        } else {
            sqlx::query(
                "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
                 FROM cloud_engine_decisions
                 WHERE engine_id = ?
                 ORDER BY updated_at DESC",
            )
            .bind(engine_id)
            .fetch_all(pool)
            .await
            .map_err(db_err)?
        };
        Ok(rows.iter().map(map_decision_row).collect())
    }

    pub(super) async fn fetch_engine_decision(
        pool: &SqlitePool,
        engine_id: &str,
        run_id: &str,
        decision_id: &str,
    ) -> Result<Option<CloudEngineDecisionView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
             FROM cloud_engine_decisions
             WHERE engine_id = ? AND run_id = ? AND decision_id = ?",
        )
        .bind(engine_id)
        .bind(run_id)
        .bind(decision_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_decision_row))
    }

    pub(super) async fn upsert_engine_decision(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        decision: &CloudDecisionReport,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let options_json =
            serde_json::to_string(&decision.options).unwrap_or_else(|_| "[]".to_owned());
        sqlx::query(
            "INSERT INTO cloud_engine_decisions (
                id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(engine_id, decision_id) DO UPDATE SET
                run_id = excluded.run_id,
                decision_type = excluded.decision_type,
                prompt = excluded.prompt,
                options_json = excluded.options_json,
                status = CASE
                    WHEN cloud_engine_decisions.status IN ('answered', 'resolved', 'timed_out')
                         AND excluded.status = 'pending'
                    THEN cloud_engine_decisions.status
                    ELSE excluded.status
                END,
                selected_option = CASE
                    WHEN cloud_engine_decisions.status IN ('answered', 'resolved', 'timed_out')
                         AND excluded.status = 'pending'
                    THEN cloud_engine_decisions.selected_option
                    ELSE COALESCE(excluded.selected_option, cloud_engine_decisions.selected_option)
                END,
                resolved_at = CASE
                    WHEN cloud_engine_decisions.status IN ('answered', 'resolved', 'timed_out')
                         AND excluded.status = 'pending'
                    THEN cloud_engine_decisions.resolved_at
                    ELSE COALESCE(excluded.resolved_at, cloud_engine_decisions.resolved_at)
                END,
                updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(&decision.decision_id)
        .bind(&decision.run_id)
        .bind(&decision.decision_type)
        .bind(&decision.prompt)
        .bind(options_json)
        .bind(&decision.status)
        .bind(&decision.selected_option)
        .bind(&decision.resolved_at)
        .bind(now)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn resolve_engine_decision(
        pool: &SqlitePool,
        engine_id: &str,
        decision_id: &str,
        selected_option: &str,
        now: &str,
    ) -> Result<CloudEngineDecisionView, CloudServiceError> {
        sqlx::query(
            "UPDATE cloud_engine_decisions
             SET status = 'answered', selected_option = ?, resolved_at = ?, updated_at = ?
             WHERE engine_id = ? AND decision_id = ?",
        )
        .bind(selected_option)
        .bind(now)
        .bind(now)
        .bind(engine_id)
        .bind(decision_id)
        .execute(pool)
        .await
        .map_err(db_err)?;

        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
             FROM cloud_engine_decisions
             WHERE engine_id = ? AND decision_id = ?",
        )
        .bind(engine_id)
        .bind(decision_id)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
        Ok(map_decision_row(&row))
    }

    pub(super) async fn enqueue_command(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        command_type: &str,
        payload: &Value,
        now: &str,
    ) -> Result<CloudCommandView, CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO cloud_commands (
                id, engine_id, user_uuid_id, command_type, payload_json, status, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, 'queued', ?, ?)",
        )
        .bind(&id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(command_type)
        .bind(payload.to_string())
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .map_err(db_err)?;

        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, command_type, payload_json, status, result_json, error_code, error_message, dispatched_at, completed_at, created_at, updated_at
             FROM cloud_commands WHERE id = ?",
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
        Ok(map_command_row(&row))
    }

    pub(super) async fn dequeue_pending_commands(
        pool: &SqlitePool,
        engine_id: &str,
        now: &str,
    ) -> Result<Vec<CloudCommandView>, CloudServiceError> {
        let mut tx = pool.begin().await.map_err(db_err)?;
        let rows = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, command_type, payload_json, status, result_json, error_code, error_message, dispatched_at, completed_at, created_at, updated_at
             FROM cloud_commands
             WHERE engine_id = ? AND status = 'queued'
             ORDER BY created_at ASC",
        )
        .bind(engine_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut commands: Vec<CloudCommandView> = rows.iter().map(map_command_row).collect();
        for cmd in &mut commands {
            sqlx::query(
                "UPDATE cloud_commands
                 SET status = 'dispatched', dispatched_at = ?, updated_at = ?
                 WHERE id = ? AND status = 'queued'",
            )
            .bind(now)
            .bind(now)
            .bind(&cmd.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            cmd.status = "dispatched".to_owned();
            cmd.dispatched_at = Some(now.to_owned());
            cmd.updated_at = now.to_owned();
        }
        tx.commit().await.map_err(db_err)?;
        Ok(commands)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn complete_command(
        pool: &SqlitePool,
        engine_id: &str,
        command_id: &str,
        status: &str,
        result: Option<&Value>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        now: &str,
    ) -> Result<Option<CloudCommandView>, CloudServiceError> {
        let res = sqlx::query(
            "UPDATE cloud_commands
             SET status = ?, result_json = ?, error_code = ?, error_message = ?, completed_at = ?, updated_at = ?
             WHERE engine_id = ? AND id = ?",
        )
        .bind(status)
        .bind(result.map(|v| v.to_string()))
        .bind(error_code)
        .bind(error_message)
        .bind(now)
        .bind(now)
        .bind(engine_id)
        .bind(command_id)
        .execute(pool)
        .await
        .map_err(db_err)?;

        if res.rows_affected() == 0 {
            return Ok(None);
        }

        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, command_type, payload_json, status, result_json, error_code, error_message, dispatched_at, completed_at, created_at, updated_at
             FROM cloud_commands WHERE engine_id = ? AND id = ?",
        )
        .bind(engine_id)
        .bind(command_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_command_row))
    }

    pub(super) async fn fetch_engine_command(
        pool: &SqlitePool,
        engine_id: &str,
        command_id: &str,
    ) -> Result<Option<CloudCommandView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, command_type, payload_json, status, result_json, error_code, error_message, dispatched_at, completed_at, created_at, updated_at
             FROM cloud_commands WHERE engine_id = ? AND id = ?",
        )
        .bind(engine_id)
        .bind(command_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_command_row))
    }

    pub(super) async fn fetch_engine_catalog(
        pool: &SqlitePool,
        engine_id: &str,
    ) -> Result<Value, CloudServiceError> {
        let raw: Option<String> =
            sqlx::query_scalar("SELECT catalog_json FROM cloud_engines WHERE id = ?")
                .bind(engine_id)
                .fetch_optional(pool)
                .await
                .map_err(db_err)?;
        Ok(raw.as_deref().map(parse_json).unwrap_or_else(|| json!({})))
    }

    pub(super) async fn apply_heartbeat_engine_update(
        pool: &SqlitePool,
        engine_id: &str,
        req: &CloudHeartbeatRequest,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let pending_types: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT command_type FROM cloud_commands
             WHERE engine_id = ? AND status IN ('queued', 'dispatched')",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;

        let has_pending_policy = pending_types
            .iter()
            .any(|t| t == "update_allocation_policy");
        let has_pending_queue = pending_types
            .iter()
            .any(|t| t == "stop_queue" || t == "resume_queue");

        let policy_val = if has_pending_policy {
            None
        } else {
            req.allocation_policy
                .as_ref()
                .map(|v| normalize_json_object(v.clone()).to_string())
        };
        let queue_val = if has_pending_queue {
            None
        } else {
            req.queue_paused.map(|b| if b { 1i64 } else { 0i64 })
        };
        let catalog_val = req
            .catalog
            .as_ref()
            .and_then(|c| serde_json::to_string(c).ok());

        sqlx::query(
            "UPDATE cloud_engines
             SET status = 'online',
                 hostname = COALESCE(?, hostname),
                 engine_version = COALESCE(?, engine_version),
                 capabilities_json = COALESCE(?, capabilities_json),
                 allocation_policy_json = COALESCE(?, allocation_policy_json),
                 queue_paused = COALESCE(?, queue_paused),
                 catalog_json = COALESCE(?, catalog_json),
                 last_heartbeat_at = ?,
                 last_error_code = NULL,
                 last_error_text = NULL,
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(req.hostname.as_deref())
        .bind(req.engine_version.as_deref())
        .bind(
            req.capabilities
                .as_ref()
                .map(|v| normalize_json_object(v.clone()).to_string()),
        )
        .bind(policy_val)
        .bind(queue_val)
        .bind(catalog_val)
        .bind(now)
        .bind(now)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn sync_engine_devices(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        devices: &[CloudDeviceReport],
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let mut tx = pool.begin().await.map_err(db_err)?;
        let current_ids: HashSet<&str> = devices.iter().map(|d| d.device_id.as_str()).collect();
        let existing_ids: Vec<String> =
            sqlx::query_scalar("SELECT device_id FROM cloud_engine_devices WHERE engine_id = ?")
                .bind(engine_id)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;

        for old_id in existing_ids {
            if !current_ids.contains(old_id.as_str()) {
                sqlx::query(
                    "DELETE FROM cloud_engine_devices WHERE engine_id = ? AND device_id = ?",
                )
                .bind(engine_id)
                .bind(&old_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
        }

        for d in devices {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO cloud_engine_devices (
                    id, engine_id, user_uuid_id, device_id, serial, display_name, state, is_active, transport_summary_json, last_seen_at, updated_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(engine_id, device_id) DO UPDATE SET
                    serial = excluded.serial,
                    display_name = excluded.display_name,
                    state = excluded.state,
                    is_active = excluded.is_active,
                    transport_summary_json = excluded.transport_summary_json,
                    last_seen_at = COALESCE(excluded.last_seen_at, cloud_engine_devices.last_seen_at),
                    updated_at = excluded.updated_at",
            )
            .bind(id)
            .bind(engine_id)
            .bind(user_uuid_id)
            .bind(&d.device_id)
            .bind(&d.serial)
            .bind(&d.display_name)
            .bind(&d.state)
            .bind(if d.is_active { 1 } else { 0 })
            .bind(normalize_json_object(d.transport_summary.clone()).to_string())
            .bind(&d.last_seen_at)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn sync_engine_groups(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        groups: &[CloudDeviceGroupReport],
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let mut tx = pool.begin().await.map_err(db_err)?;
        let pending_payloads: Vec<String> = sqlx::query_scalar(
            "SELECT payload_json FROM cloud_commands
             WHERE engine_id = ?
               AND status IN ('queued', 'dispatched')
               AND command_type IN (
                   'create_device_group',
                   'update_device_group',
                   'delete_device_group',
                   'add_device_group_member',
                   'remove_device_group_member'
               )",
        )
        .bind(engine_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut protected_group_ids = HashSet::new();
        for raw in pending_payloads {
            if let Ok(val) = serde_json::from_str::<Value>(&raw)
                && let Some(gid) = val.get("group_id").and_then(Value::as_str)
            {
                protected_group_ids.insert(gid.to_owned());
            }
        }

        let current_ids: HashSet<&str> = groups.iter().map(|g| g.group_id.as_str()).collect();
        let existing_ids: Vec<String> =
            sqlx::query_scalar("SELECT group_id FROM cloud_engine_groups WHERE engine_id = ?")
                .bind(engine_id)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;

        for old_id in existing_ids {
            if !current_ids.contains(old_id.as_str()) && !protected_group_ids.contains(&old_id) {
                sqlx::query("DELETE FROM cloud_engine_groups WHERE engine_id = ? AND group_id = ?")
                    .bind(engine_id)
                    .bind(&old_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
            }
        }

        for g in groups {
            if protected_group_ids.contains(&g.group_id) {
                continue;
            }
            let id = Uuid::new_v4().to_string();
            let members_json =
                serde_json::to_string(&g.member_device_ids).unwrap_or_else(|_| "[]".to_owned());
            sqlx::query(
                "INSERT INTO cloud_engine_groups (
                    id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(engine_id, group_id) DO UPDATE SET
                    name = excluded.name,
                    description = excluded.description,
                    member_device_ids_json = excluded.member_device_ids_json,
                    is_active = excluded.is_active,
                    updated_at = excluded.updated_at",
            )
            .bind(id)
            .bind(engine_id)
            .bind(user_uuid_id)
            .bind(&g.group_id)
            .bind(&g.name)
            .bind(&g.description)
            .bind(members_json)
            .bind(if g.is_active { 1 } else { 0 })
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn insert_engine_stats(
        pool: &SqlitePool,
        engine_id: &str,
        user_uuid_id: &str,
        stats: &CloudStatsReport,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO cloud_engine_stats (
                id, engine_id, user_uuid_id, cpu_percent, memory_used_mb, memory_total_mb,
                active_devices, online_devices, queued_runs, running_runs, metrics_json, captured_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(stats.cpu_percent)
        .bind(stats.memory_used_mb)
        .bind(stats.memory_total_mb)
        .bind(stats.active_devices)
        .bind(stats.online_devices)
        .bind(stats.queued_runs)
        .bind(stats.running_runs)
        .bind(normalize_json_object(stats.metrics.clone()).to_string())
        .bind(now)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn fetch_local_enrollment(
        pool: &SqlitePool,
    ) -> Result<Option<LocalEnrollmentRow>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT engine_id, engine_name, user_uuid_id, cloud_base_url, enrollment_status, communication_status, engine_token, disconnected_by, disconnected_at, last_heartbeat_at, last_sync_at, last_error_code, last_error_text
             FROM cloud_enrollment
             ORDER BY updated_at DESC
             LIMIT 1",
        )
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_local_row))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn save_local_enrollment(
        pool: &SqlitePool,
        engine_id: &str,
        engine_name: Option<&str>,
        user_uuid_id: Option<&str>,
        cloud_base_url: &str,
        engine_token: &str,
        token_hash: &str,
        enrollment_status: &str,
        communication_status: &str,
        now: &str,
    ) -> Result<LocalEnrollmentRow, CloudServiceError> {
        let mut tx = pool.begin().await.map_err(db_err)?;
        sqlx::query("DELETE FROM cloud_enrollment WHERE engine_id != ?")
            .bind(engine_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

        let id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO cloud_enrollment (
                id, user_uuid_id, engine_id, engine_name, cloud_base_url, enrollment_status,
                communication_status, token_hash, engine_token_hash, engine_token,
                disconnected_by, disconnected_at, last_error_code, last_error_text,
                last_sync_at, metadata_json, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, ?, '{}', ?, ?)
             ON CONFLICT(engine_id) DO UPDATE SET
                user_uuid_id = COALESCE(excluded.user_uuid_id, cloud_enrollment.user_uuid_id),
                engine_name = COALESCE(excluded.engine_name, cloud_enrollment.engine_name),
                cloud_base_url = excluded.cloud_base_url,
                enrollment_status = excluded.enrollment_status,
                communication_status = excluded.communication_status,
                token_hash = excluded.token_hash,
                engine_token_hash = excluded.engine_token_hash,
                engine_token = excluded.engine_token,
                disconnected_by = NULL,
                disconnected_at = NULL,
                last_error_code = NULL,
                last_error_text = NULL,
                last_sync_at = excluded.last_sync_at,
                updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(user_uuid_id)
        .bind(engine_id)
        .bind(engine_name)
        .bind(cloud_base_url)
        .bind(enrollment_status)
        .bind(communication_status)
        .bind(token_hash)
        .bind(token_hash)
        .bind(engine_token)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;
        fetch_local_enrollment(pool)
            .await?
            .ok_or_else(|| CloudServiceError::Internal {
                text: "Local cloud enrollment row vanished after save.".to_owned(),
            })
    }

    pub(super) async fn mark_local_disconnected(
        pool: &SqlitePool,
        engine_id: &str,
        disconnected_by: &str,
        error_code: Option<&str>,
        error_text: Option<&str>,
        now: &str,
    ) -> Result<LocalEnrollmentRow, CloudServiceError> {
        sqlx::query(
            "UPDATE cloud_enrollment
             SET enrollment_status = 'disconnected',
                 communication_status = 'disconnected',
                 disconnected_by = ?,
                 disconnected_at = ?,
                 engine_token = NULL,
                 engine_token_hash = NULL,
                 token_hash = NULL,
                 last_error_code = ?,
                 last_error_text = ?,
                 updated_at = ?
             WHERE engine_id = ?",
        )
        .bind(disconnected_by)
        .bind(now)
        .bind(error_code)
        .bind(error_text)
        .bind(now)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;

        fetch_local_enrollment(pool)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "enrollment_not_found",
                text: "Local cloud enrollment was not found.".to_owned(),
            })
    }

    pub(super) async fn mark_local_sync_success(
        pool: &SqlitePool,
        engine_id: &str,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        sqlx::query(
            "UPDATE cloud_enrollment
             SET communication_status = 'connected',
                 last_heartbeat_at = ?,
                 last_sync_at = ?,
                 last_error_code = NULL,
                 last_error_text = NULL,
                 updated_at = ?
             WHERE engine_id = ? AND enrollment_status = 'enrolled'",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn mark_local_communication_failed(
        pool: &SqlitePool,
        engine_id: &str,
        code: &str,
        text: &str,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        sqlx::query(
            "UPDATE cloud_enrollment
             SET communication_status = 'communication_failed',
                 last_error_code = ?,
                 last_error_text = ?,
                 updated_at = ?
             WHERE engine_id = ? AND enrollment_status = 'enrolled'",
        )
        .bind(code)
        .bind(text)
        .bind(now)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}

mod pg {
    use super::*;

    fn map_engine_record(row: &sqlx::postgres::PgRow) -> CloudEngineRecord {
        let last_hb: Option<DateTime<Utc>> = row.get("last_heartbeat_at");
        let enrolled_at: DateTime<Utc> = row.get("enrolled_at");
        let disconnected_at: Option<DateTime<Utc>> = row.get("disconnected_at");
        let created_at: DateTime<Utc> = row.get("created_at");
        let updated_at: DateTime<Utc> = row.get("updated_at");
        CloudEngineRecord {
            view: CloudEngineView {
                id: row.get("id"),
                user_uuid_id: row.get("user_uuid_id"),
                name: row.get("name"),
                hostname: row.get("hostname"),
                engine_version: row.get("engine_version"),
                status: row.get("status"),
                capabilities: row.get("capabilities_json"),
                allocation_policy: row.get("allocation_policy_json"),
                queue_paused: row.get("queue_paused"),
                last_heartbeat_at: last_hb.map(format_pg_ts),
                enrolled_at: format_pg_ts(enrolled_at),
                disconnected_by: row.get("disconnected_by"),
                disconnected_at: disconnected_at.map(format_pg_ts),
                last_error_code: row.get("last_error_code"),
                last_error_text: row.get("last_error_text"),
                created_at: format_pg_ts(created_at),
                updated_at: format_pg_ts(updated_at),
            },
            auth_token_hash: row.get("auth_token_hash"),
        }
    }

    fn map_group_row(row: &sqlx::postgres::PgRow) -> CloudEngineGroupView {
        let members_val: Value = row.get("member_device_ids_json");
        let members: Vec<String> = serde_json::from_value(members_val).unwrap_or_default();
        let updated_at: DateTime<Utc> = row.get("updated_at");
        CloudEngineGroupView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            group_id: row.get("group_id"),
            name: row.get("name"),
            description: row.get("description"),
            member_device_ids: members,
            is_active: row.get("is_active"),
            updated_at: format_pg_ts(updated_at),
        }
    }

    fn map_run_row(row: &sqlx::postgres::PgRow) -> CloudEngineRunView {
        let started_at: Option<DateTime<Utc>> = row.get("started_at");
        let finished_at: Option<DateTime<Utc>> = row.get("finished_at");
        let updated_at: DateTime<Utc> = row.get("updated_at");
        CloudEngineRunView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            run_id: row.get("run_id"),
            flow_id: row.get("flow_id"),
            device_id: row.get("device_id"),
            status: row.get("status"),
            progress_percent: row.get("progress_percent"),
            summary: row.get("summary_json"),
            started_at: started_at.map(format_pg_ts),
            finished_at: finished_at.map(format_pg_ts),
            updated_at: format_pg_ts(updated_at),
        }
    }

    fn map_decision_row(row: &sqlx::postgres::PgRow) -> CloudEngineDecisionView {
        let options_val: Value = row.get("options_json");
        let options: Vec<Value> = serde_json::from_value(options_val).unwrap_or_default();
        let resolved_at: Option<DateTime<Utc>> = row.get("resolved_at");
        let updated_at: DateTime<Utc> = row.get("updated_at");
        CloudEngineDecisionView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            decision_id: row.get("decision_id"),
            run_id: row.get("run_id"),
            decision_type: row.get("decision_type"),
            prompt: row.get("prompt"),
            options,
            status: row.get("status"),
            selected_option: row.get("selected_option"),
            resolved_at: resolved_at.map(format_pg_ts),
            updated_at: format_pg_ts(updated_at),
        }
    }

    fn map_command_row(row: &sqlx::postgres::PgRow) -> CloudCommandView {
        let dispatched_at: Option<DateTime<Utc>> = row.get("dispatched_at");
        let completed_at: Option<DateTime<Utc>> = row.get("completed_at");
        let created_at: DateTime<Utc> = row.get("created_at");
        let updated_at: DateTime<Utc> = row.get("updated_at");
        CloudCommandView {
            id: row.get("id"),
            engine_id: row.get("engine_id"),
            user_uuid_id: row.get("user_uuid_id"),
            command_type: row.get("command_type"),
            payload: row.get("payload_json"),
            status: row.get("status"),
            result: row.get("result_json"),
            error_code: row.get("error_code"),
            error_message: row.get("error_message"),
            dispatched_at: dispatched_at.map(format_pg_ts),
            completed_at: completed_at.map(format_pg_ts),
            created_at: format_pg_ts(created_at),
            updated_at: format_pg_ts(updated_at),
        }
    }

    fn map_local_row(row: &sqlx::postgres::PgRow) -> LocalEnrollmentRow {
        let disconnected_at: Option<DateTime<Utc>> = row.get("disconnected_at");
        let last_heartbeat_at: Option<DateTime<Utc>> = row.get("last_heartbeat_at");
        let last_sync_at: Option<DateTime<Utc>> = row.get("last_sync_at");
        LocalEnrollmentRow {
            engine_id: row.get("engine_id"),
            engine_name: row.get("engine_name"),
            user_uuid_id: row.get("user_uuid_id"),
            cloud_base_url: row.get("cloud_base_url"),
            enrollment_status: row.get("enrollment_status"),
            communication_status: row.get("communication_status"),
            engine_token: row.get("engine_token"),
            disconnected_by: row.get("disconnected_by"),
            disconnected_at: disconnected_at.map(format_pg_ts),
            last_heartbeat_at: last_heartbeat_at.map(format_pg_ts),
            last_sync_at: last_sync_at.map(format_pg_ts),
            last_error_code: row.get("last_error_code"),
            last_error_text: row.get("last_error_text"),
        }
    }

    const ENGINE_SELECT: &str = "SELECT id, user_uuid_id, name, hostname, engine_version, status, auth_token_hash, capabilities_json, allocation_policy_json, queue_paused, last_heartbeat_at, enrolled_at, disconnected_by, disconnected_at, last_error_code, last_error_text, created_at, updated_at FROM cloud_engines";

    pub(super) async fn fetch_engine_record(
        pool: &PgPool,
        engine_id: &str,
    ) -> Result<Option<CloudEngineRecord>, CloudServiceError> {
        let sql = format!("{ENGINE_SELECT} WHERE id = $1");
        let row = sqlx::query(&sql)
            .bind(engine_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
        Ok(row.as_ref().map(map_engine_record))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upsert_enrolled_engine(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        name: &str,
        hostname: Option<&str>,
        engine_version: Option<&str>,
        auth_token_hash: &str,
        capabilities: &Value,
        now: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        sqlx::query(
            "INSERT INTO cloud_engines (
                id, user_uuid_id, name, hostname, engine_version, status, auth_token_hash,
                capabilities_json, allocation_policy_json, queue_paused, enrolled_at,
                disconnected_by, disconnected_at, last_error_code, last_error_text,
                created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, 'enrolled', $6, $7, '{}'::jsonb, FALSE, $8, NULL, NULL, NULL, NULL, $8, $8)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                hostname = COALESCE(excluded.hostname, cloud_engines.hostname),
                engine_version = COALESCE(excluded.engine_version, cloud_engines.engine_version),
                status = 'enrolled',
                auth_token_hash = excluded.auth_token_hash,
                capabilities_json = excluded.capabilities_json,
                enrolled_at = excluded.enrolled_at,
                disconnected_by = NULL,
                disconnected_at = NULL,
                last_error_code = NULL,
                last_error_text = NULL,
                updated_at = excluded.updated_at",
        )
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(name)
        .bind(hostname)
        .bind(engine_version)
        .bind(auth_token_hash)
        .bind(capabilities)
        .bind(ts)
        .execute(pool)
        .await
        .map_err(db_err)?;

        let rec = fetch_engine_record(pool, engine_id).await?.ok_or_else(|| {
            CloudServiceError::Internal {
                text: "Enrolled engine vanished after insert.".to_owned(),
            }
        })?;
        Ok(rec.view)
    }

    pub(super) async fn list_engines_for_owner(
        pool: &PgPool,
        user_uuid_id: &str,
    ) -> Result<Vec<CloudEngineView>, CloudServiceError> {
        let sql = format!("{ENGINE_SELECT} WHERE user_uuid_id = $1 ORDER BY created_at DESC");
        let rows = sqlx::query(&sql)
            .bind(user_uuid_id)
            .fetch_all(pool)
            .await
            .map_err(db_err)?;
        Ok(rows.iter().map(|r| map_engine_record(r).view).collect())
    }

    pub(super) async fn delete_engine(
        pool: &PgPool,
        engine_id: &str,
    ) -> Result<(), CloudServiceError> {
        sqlx::query("DELETE FROM cloud_engines WHERE id = $1")
            .bind(engine_id)
            .execute(pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn mark_engine_disconnected(
        pool: &PgPool,
        engine_id: &str,
        disconnected_by: &str,
        now: &str,
    ) -> Result<CloudEngineView, CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        let mut tx = pool.begin().await.map_err(db_err)?;
        sqlx::query(
            "UPDATE cloud_engines
             SET status = 'disconnected',
                 auth_token_hash = '',
                 disconnected_by = $1,
                 disconnected_at = $2,
                 updated_at = $2
             WHERE id = $3",
        )
        .bind(disconnected_by)
        .bind(ts)
        .bind(engine_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        sqlx::query(
            "UPDATE cloud_commands
             SET status = 'cancelled',
                 error_code = 'engine_disconnected',
                 error_message = 'Engine disconnected before command completion.',
                 completed_at = $1,
                 updated_at = $1
             WHERE engine_id = $2 AND status IN ('queued', 'dispatched')",
        )
        .bind(ts)
        .bind(engine_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;

        let rec = fetch_engine_record(pool, engine_id).await?.ok_or_else(|| {
            CloudServiceError::NotFound {
                code: "engine_not_found",
                text: format!("Engine '{engine_id}' was not found."),
            }
        })?;
        Ok(rec.view)
    }

    pub(super) async fn fetch_engine_stats(
        pool: &PgPool,
        engine: &CloudEngineView,
    ) -> Result<CloudEngineStatsView, CloudServiceError> {
        let latest = sqlx::query(
            "SELECT cpu_percent, memory_used_mb, memory_total_mb, active_devices, online_devices, queued_runs, running_runs, metrics_json, captured_at
             FROM cloud_engine_stats
             WHERE engine_id = $1
             ORDER BY captured_at DESC
             LIMIT 1",
        )
        .bind(&engine.id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;

        let total_devices: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cloud_engine_devices WHERE engine_id = $1")
                .bind(&engine.id)
                .fetch_one(pool)
                .await
                .map_err(db_err)?;

        let pending_decisions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM cloud_engine_decisions WHERE engine_id = $1 AND status = 'pending'",
        )
        .bind(&engine.id)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;

        if let Some(row) = latest {
            let captured_at: DateTime<Utc> = row.get("captured_at");
            Ok(CloudEngineStatsView {
                engine_id: engine.id.clone(),
                user_uuid_id: engine.user_uuid_id.clone(),
                engine_status: engine.status.clone(),
                queue_paused: engine.queue_paused,
                cpu_percent: row.get("cpu_percent"),
                memory_used_mb: row.get("memory_used_mb"),
                memory_total_mb: row.get("memory_total_mb"),
                active_devices: row.get("active_devices"),
                online_devices: row.get("online_devices"),
                total_devices,
                queued_runs: row.get("queued_runs"),
                running_runs: row.get("running_runs"),
                pending_decisions,
                metrics: row.get("metrics_json"),
                captured_at: Some(format_pg_ts(captured_at)),
            })
        } else {
            Ok(CloudEngineStatsView {
                engine_id: engine.id.clone(),
                user_uuid_id: engine.user_uuid_id.clone(),
                engine_status: engine.status.clone(),
                queue_paused: engine.queue_paused,
                cpu_percent: 0.0,
                memory_used_mb: 0,
                memory_total_mb: 0,
                active_devices: 0,
                online_devices: 0,
                total_devices,
                queued_runs: 0,
                running_runs: 0,
                pending_decisions,
                metrics: json!({}),
                captured_at: None,
            })
        }
    }

    pub(super) async fn list_engine_devices(
        pool: &PgPool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineDeviceView>, CloudServiceError> {
        let rows = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, device_id, serial, display_name, state, is_active, transport_summary_json, last_seen_at, updated_at
             FROM cloud_engine_devices
             WHERE engine_id = $1
             ORDER BY display_name ASC, serial ASC",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;

        Ok(rows
            .iter()
            .map(|row| {
                let last_seen: Option<DateTime<Utc>> = row.get("last_seen_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");
                CloudEngineDeviceView {
                    id: row.get("id"),
                    engine_id: row.get("engine_id"),
                    user_uuid_id: row.get("user_uuid_id"),
                    device_id: row.get("device_id"),
                    serial: row.get("serial"),
                    display_name: row.get("display_name"),
                    state: row.get("state"),
                    is_active: row.get("is_active"),
                    transport_summary: row.get("transport_summary_json"),
                    last_seen_at: last_seen.map(format_pg_ts),
                    updated_at: format_pg_ts(updated_at),
                }
            })
            .collect())
    }

    pub(super) async fn update_engine_allocation_policy(
        pool: &PgPool,
        engine_id: &str,
        policy: &Value,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        sqlx::query(
            "UPDATE cloud_engines SET allocation_policy_json = $1, updated_at = $2 WHERE id = $3",
        )
        .bind(policy)
        .bind(ts)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn update_engine_queue_paused(
        pool: &PgPool,
        engine_id: &str,
        paused: bool,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        sqlx::query("UPDATE cloud_engines SET queue_paused = $1, updated_at = $2 WHERE id = $3")
            .bind(paused)
            .bind(ts)
            .bind(engine_id)
            .execute(pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn list_device_groups(
        pool: &PgPool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineGroupView>, CloudServiceError> {
        let rows = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
             FROM cloud_engine_groups
             WHERE engine_id = $1
             ORDER BY name ASC",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;
        Ok(rows.iter().map(map_group_row).collect())
    }

    pub(super) async fn fetch_device_group(
        pool: &PgPool,
        engine_id: &str,
        group_id: &str,
    ) -> Result<Option<CloudEngineGroupView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
             FROM cloud_engine_groups
             WHERE engine_id = $1 AND group_id = $2",
        )
        .bind(engine_id)
        .bind(group_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_group_row))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upsert_device_group(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        group_id: &str,
        name: &str,
        description: Option<&str>,
        member_device_ids: &[String],
        is_active: bool,
        now: &str,
    ) -> Result<CloudEngineGroupView, CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let ts = parse_pg_ts(now)?;
        let members_json = json!(member_device_ids);
        sqlx::query(
            "INSERT INTO cloud_engine_groups (
                id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT(engine_id, group_id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                member_device_ids_json = excluded.member_device_ids_json,
                is_active = excluded.is_active,
                updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(group_id)
        .bind(name)
        .bind(description)
        .bind(members_json)
        .bind(is_active)
        .bind(ts)
        .execute(pool)
        .await
        .map_err(db_err)?;

        fetch_device_group(pool, engine_id, group_id)
            .await?
            .ok_or_else(|| CloudServiceError::Internal {
                text: "Device group vanished after upsert.".to_owned(),
            })
    }

    pub(super) async fn delete_device_group(
        pool: &PgPool,
        engine_id: &str,
        group_id: &str,
    ) -> Result<bool, CloudServiceError> {
        let res =
            sqlx::query("DELETE FROM cloud_engine_groups WHERE engine_id = $1 AND group_id = $2")
                .bind(engine_id)
                .bind(group_id)
                .execute(pool)
                .await
                .map_err(db_err)?;
        Ok(res.rows_affected() > 0)
    }

    pub(super) async fn list_engine_runs(
        pool: &PgPool,
        engine_id: &str,
    ) -> Result<Vec<CloudEngineRunView>, CloudServiceError> {
        let rows = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, started_at, finished_at, updated_at
             FROM cloud_engine_runs
             WHERE engine_id = $1
             ORDER BY updated_at DESC",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;
        Ok(rows.iter().map(map_run_row).collect())
    }

    pub(super) async fn fetch_engine_run(
        pool: &PgPool,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Option<CloudEngineRunView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, started_at, finished_at, updated_at
             FROM cloud_engine_runs
             WHERE engine_id = $1 AND run_id = $2",
        )
        .bind(engine_id)
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_run_row))
    }

    pub(super) async fn fetch_engine_run_projections(
        pool: &PgPool,
        engine_id: &str,
        run_id: &str,
    ) -> Result<Option<(CloudEngineRunView, Value, Value, Value)>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, progress_json, steps_json, events_json, started_at, finished_at, updated_at
             FROM cloud_engine_runs
             WHERE engine_id = $1 AND run_id = $2",
        )
        .bind(engine_id)
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(|r| {
            let progress: Value = r.get("progress_json");
            let steps: Value = r.get("steps_json");
            let events: Value = r.get("events_json");
            (map_run_row(r), progress, steps, events)
        }))
    }

    pub(super) async fn upsert_engine_run(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        run: &CloudRunReport,
        now: &str,
    ) -> Result<CloudEngineRunView, CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let ts = parse_pg_ts(now)?;
        let started_ts = parse_opt_pg_ts(run.started_at.as_deref())?;
        let finished_ts = parse_opt_pg_ts(run.finished_at.as_deref())?;
        let progress_json = run
            .progress
            .as_ref()
            .map(|v| normalize_json_object(v.clone()));
        let steps_json = run.steps.as_ref().map(|v| Value::Array(v.clone()));
        let events_json = run.events.as_ref().map(|v| Value::Array(v.clone()));
        sqlx::query(
            "INSERT INTO cloud_engine_runs (
                id, engine_id, user_uuid_id, run_id, flow_id, device_id, status, progress_percent, summary_json, progress_json, steps_json, events_json, started_at, finished_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, COALESCE($10, '{}'::jsonb), COALESCE($11, '[]'::jsonb), COALESCE($12, '[]'::jsonb), $13, $14, $15)
             ON CONFLICT(engine_id, run_id) DO UPDATE SET
                flow_id = COALESCE(excluded.flow_id, cloud_engine_runs.flow_id),
                device_id = COALESCE(excluded.device_id, cloud_engine_runs.device_id),
                status = excluded.status,
                progress_percent = excluded.progress_percent,
                summary_json = excluded.summary_json,
                progress_json = COALESCE($10, cloud_engine_runs.progress_json),
                steps_json = COALESCE($11, cloud_engine_runs.steps_json),
                events_json = COALESCE($12, cloud_engine_runs.events_json),
                started_at = COALESCE(excluded.started_at, cloud_engine_runs.started_at),
                finished_at = COALESCE(excluded.finished_at, cloud_engine_runs.finished_at),
                updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(&run.run_id)
        .bind(&run.flow_id)
        .bind(&run.device_id)
        .bind(&run.status)
        .bind(run.progress_percent)
        .bind(normalize_json_object(run.summary.clone()))
        .bind(progress_json)
        .bind(steps_json)
        .bind(events_json)
        .bind(started_ts)
        .bind(finished_ts)
        .bind(ts)
        .execute(pool)
        .await
        .map_err(db_err)?;

        fetch_engine_run(pool, engine_id, &run.run_id)
            .await?
            .ok_or_else(|| CloudServiceError::Internal {
                text: "Run vanished after upsert.".to_owned(),
            })
    }

    pub(super) async fn list_engine_decisions(
        pool: &PgPool,
        engine_id: &str,
        status_filter: Option<&str>,
    ) -> Result<Vec<CloudEngineDecisionView>, CloudServiceError> {
        let rows = if let Some(status) = status_filter.map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query(
                "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
                 FROM cloud_engine_decisions
                 WHERE engine_id = $1 AND status = $2
                 ORDER BY updated_at DESC",
            )
            .bind(engine_id)
            .bind(status)
            .fetch_all(pool)
            .await
            .map_err(db_err)?
        } else {
            sqlx::query(
                "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
                 FROM cloud_engine_decisions
                 WHERE engine_id = $1
                 ORDER BY updated_at DESC",
            )
            .bind(engine_id)
            .fetch_all(pool)
            .await
            .map_err(db_err)?
        };
        Ok(rows.iter().map(map_decision_row).collect())
    }

    pub(super) async fn fetch_engine_decision(
        pool: &PgPool,
        engine_id: &str,
        run_id: &str,
        decision_id: &str,
    ) -> Result<Option<CloudEngineDecisionView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
             FROM cloud_engine_decisions
             WHERE engine_id = $1 AND run_id = $2 AND decision_id = $3",
        )
        .bind(engine_id)
        .bind(run_id)
        .bind(decision_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_decision_row))
    }

    pub(super) async fn upsert_engine_decision(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        decision: &CloudDecisionReport,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let ts = parse_pg_ts(now)?;
        let resolved_ts = parse_opt_pg_ts(decision.resolved_at.as_deref())?;
        let options_json = json!(decision.options);
        sqlx::query(
            "INSERT INTO cloud_engine_decisions (
                id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT(engine_id, decision_id) DO UPDATE SET
                run_id = excluded.run_id,
                decision_type = excluded.decision_type,
                prompt = excluded.prompt,
                options_json = excluded.options_json,
                status = CASE
                    WHEN cloud_engine_decisions.status IN ('answered', 'resolved', 'timed_out')
                         AND excluded.status = 'pending'
                    THEN cloud_engine_decisions.status
                    ELSE excluded.status
                END,
                selected_option = CASE
                    WHEN cloud_engine_decisions.status IN ('answered', 'resolved', 'timed_out')
                         AND excluded.status = 'pending'
                    THEN cloud_engine_decisions.selected_option
                    ELSE COALESCE(excluded.selected_option, cloud_engine_decisions.selected_option)
                END,
                resolved_at = CASE
                    WHEN cloud_engine_decisions.status IN ('answered', 'resolved', 'timed_out')
                         AND excluded.status = 'pending'
                    THEN cloud_engine_decisions.resolved_at
                    ELSE COALESCE(excluded.resolved_at, cloud_engine_decisions.resolved_at)
                END,
                updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(&decision.decision_id)
        .bind(&decision.run_id)
        .bind(&decision.decision_type)
        .bind(&decision.prompt)
        .bind(options_json)
        .bind(&decision.status)
        .bind(&decision.selected_option)
        .bind(resolved_ts)
        .bind(ts)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn resolve_engine_decision(
        pool: &PgPool,
        engine_id: &str,
        decision_id: &str,
        selected_option: &str,
        now: &str,
    ) -> Result<CloudEngineDecisionView, CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        sqlx::query(
            "UPDATE cloud_engine_decisions
             SET status = 'answered', selected_option = $1, resolved_at = $2, updated_at = $2
             WHERE engine_id = $3 AND decision_id = $4",
        )
        .bind(selected_option)
        .bind(ts)
        .bind(engine_id)
        .bind(decision_id)
        .execute(pool)
        .await
        .map_err(db_err)?;

        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, decision_id, run_id, decision_type, prompt, options_json, status, selected_option, resolved_at, updated_at
             FROM cloud_engine_decisions
             WHERE engine_id = $1 AND decision_id = $2",
        )
        .bind(engine_id)
        .bind(decision_id)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
        Ok(map_decision_row(&row))
    }

    pub(super) async fn enqueue_command(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        command_type: &str,
        payload: &Value,
        now: &str,
    ) -> Result<CloudCommandView, CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let ts = parse_pg_ts(now)?;
        let row = sqlx::query(
            "INSERT INTO cloud_commands (
                id, engine_id, user_uuid_id, command_type, payload_json, status, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, 'queued', $6, $6)
             RETURNING id, engine_id, user_uuid_id, command_type, payload_json, status, result_json, error_code, error_message, dispatched_at, completed_at, created_at, updated_at",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(command_type)
        .bind(payload)
        .bind(ts)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
        Ok(map_command_row(&row))
    }

    pub(super) async fn dequeue_pending_commands(
        pool: &PgPool,
        engine_id: &str,
        now: &str,
    ) -> Result<Vec<CloudCommandView>, CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        let mut tx = pool.begin().await.map_err(db_err)?;
        let rows = sqlx::query(
            "WITH target AS (
                SELECT id FROM cloud_commands
                WHERE engine_id = $1 AND status = 'queued'
                ORDER BY created_at ASC
                FOR UPDATE SKIP LOCKED
             )
             UPDATE cloud_commands c
             SET status = 'dispatched', dispatched_at = $2, updated_at = $2
             FROM target
             WHERE c.id = target.id
             RETURNING c.id, c.engine_id, c.user_uuid_id, c.command_type, c.payload_json, c.status, c.result_json, c.error_code, c.error_message, c.dispatched_at, c.completed_at, c.created_at, c.updated_at",
        )
        .bind(engine_id)
        .bind(ts)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut commands: Vec<CloudCommandView> = rows.iter().map(map_command_row).collect();
        commands.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        tx.commit().await.map_err(db_err)?;
        Ok(commands)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn complete_command(
        pool: &PgPool,
        engine_id: &str,
        command_id: &str,
        status: &str,
        result: Option<&Value>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        now: &str,
    ) -> Result<Option<CloudCommandView>, CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        let row = sqlx::query(
            "UPDATE cloud_commands
             SET status = $1, result_json = $2, error_code = $3, error_message = $4, completed_at = $5, updated_at = $5
             WHERE engine_id = $6 AND id = $7
             RETURNING id, engine_id, user_uuid_id, command_type, payload_json, status, result_json, error_code, error_message, dispatched_at, completed_at, created_at, updated_at",
        )
        .bind(status)
        .bind(result)
        .bind(error_code)
        .bind(error_message)
        .bind(ts)
        .bind(engine_id)
        .bind(command_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_command_row))
    }

    pub(super) async fn fetch_engine_command(
        pool: &PgPool,
        engine_id: &str,
        command_id: &str,
    ) -> Result<Option<CloudCommandView>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT id, engine_id, user_uuid_id, command_type, payload_json, status, result_json, error_code, error_message, dispatched_at, completed_at, created_at, updated_at
             FROM cloud_commands WHERE engine_id = $1 AND id = $2",
        )
        .bind(engine_id)
        .bind(command_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_command_row))
    }

    pub(super) async fn fetch_engine_catalog(
        pool: &PgPool,
        engine_id: &str,
    ) -> Result<Value, CloudServiceError> {
        let val: Option<Value> =
            sqlx::query_scalar("SELECT catalog_json FROM cloud_engines WHERE id = $1")
                .bind(engine_id)
                .fetch_optional(pool)
                .await
                .map_err(db_err)?;
        Ok(val.unwrap_or_else(|| json!({})))
    }

    pub(super) async fn apply_heartbeat_engine_update(
        pool: &PgPool,
        engine_id: &str,
        req: &CloudHeartbeatRequest,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        let pending_types: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT command_type FROM cloud_commands
             WHERE engine_id = $1 AND status IN ('queued', 'dispatched')",
        )
        .bind(engine_id)
        .fetch_all(pool)
        .await
        .map_err(db_err)?;

        let has_pending_policy = pending_types
            .iter()
            .any(|t| t == "update_allocation_policy");
        let has_pending_queue = pending_types
            .iter()
            .any(|t| t == "stop_queue" || t == "resume_queue");

        let caps = req
            .capabilities
            .as_ref()
            .map(|v| normalize_json_object(v.clone()));
        let policy = if has_pending_policy {
            None
        } else {
            req.allocation_policy
                .as_ref()
                .map(|v| normalize_json_object(v.clone()))
        };
        let queue_paused = if has_pending_queue {
            None
        } else {
            req.queue_paused
        };
        let catalog = req
            .catalog
            .as_ref()
            .and_then(|c| serde_json::to_value(c).ok());

        sqlx::query(
            "UPDATE cloud_engines
             SET status = 'online',
                 hostname = COALESCE($1, hostname),
                 engine_version = COALESCE($2, engine_version),
                 capabilities_json = COALESCE($3, capabilities_json),
                 allocation_policy_json = COALESCE($4, allocation_policy_json),
                 queue_paused = COALESCE($5, queue_paused),
                 catalog_json = COALESCE($6, catalog_json),
                 last_heartbeat_at = $7,
                 last_error_code = NULL,
                 last_error_text = NULL,
                 updated_at = $7
             WHERE id = $8",
        )
        .bind(req.hostname.as_deref())
        .bind(req.engine_version.as_deref())
        .bind(caps)
        .bind(policy)
        .bind(queue_paused)
        .bind(catalog)
        .bind(ts)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn sync_engine_devices(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        devices: &[CloudDeviceReport],
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        let mut tx = pool.begin().await.map_err(db_err)?;
        let current_ids: HashSet<&str> = devices.iter().map(|d| d.device_id.as_str()).collect();
        let existing_ids: Vec<String> =
            sqlx::query_scalar("SELECT device_id FROM cloud_engine_devices WHERE engine_id = $1")
                .bind(engine_id)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;

        for old_id in existing_ids {
            if !current_ids.contains(old_id.as_str()) {
                sqlx::query(
                    "DELETE FROM cloud_engine_devices WHERE engine_id = $1 AND device_id = $2",
                )
                .bind(engine_id)
                .bind(&old_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
        }

        for d in devices {
            let id = Uuid::new_v4().to_string();
            let last_seen = parse_opt_pg_ts(d.last_seen_at.as_deref())?;
            sqlx::query(
                "INSERT INTO cloud_engine_devices (
                    id, engine_id, user_uuid_id, device_id, serial, display_name, state, is_active, transport_summary_json, last_seen_at, updated_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                 ON CONFLICT(engine_id, device_id) DO UPDATE SET
                    serial = excluded.serial,
                    display_name = excluded.display_name,
                    state = excluded.state,
                    is_active = excluded.is_active,
                    transport_summary_json = excluded.transport_summary_json,
                    last_seen_at = COALESCE(excluded.last_seen_at, cloud_engine_devices.last_seen_at),
                    updated_at = excluded.updated_at",
            )
            .bind(id)
            .bind(engine_id)
            .bind(user_uuid_id)
            .bind(&d.device_id)
            .bind(&d.serial)
            .bind(&d.display_name)
            .bind(&d.state)
            .bind(d.is_active)
            .bind(normalize_json_object(d.transport_summary.clone()))
            .bind(last_seen)
            .bind(ts)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn sync_engine_groups(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        groups: &[CloudDeviceGroupReport],
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        let mut tx = pool.begin().await.map_err(db_err)?;
        let pending_payloads: Vec<Value> = sqlx::query_scalar(
            "SELECT payload_json FROM cloud_commands
             WHERE engine_id = $1
               AND status IN ('queued', 'dispatched')
               AND command_type IN (
                   'create_device_group',
                   'update_device_group',
                   'delete_device_group',
                   'add_device_group_member',
                   'remove_device_group_member'
               )",
        )
        .bind(engine_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut protected_group_ids = HashSet::new();
        for val in pending_payloads {
            if let Some(gid) = val.get("group_id").and_then(Value::as_str) {
                protected_group_ids.insert(gid.to_owned());
            }
        }

        let current_ids: HashSet<&str> = groups.iter().map(|g| g.group_id.as_str()).collect();
        let existing_ids: Vec<String> =
            sqlx::query_scalar("SELECT group_id FROM cloud_engine_groups WHERE engine_id = $1")
                .bind(engine_id)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;

        for old_id in existing_ids {
            if !current_ids.contains(old_id.as_str()) && !protected_group_ids.contains(&old_id) {
                sqlx::query(
                    "DELETE FROM cloud_engine_groups WHERE engine_id = $1 AND group_id = $2",
                )
                .bind(engine_id)
                .bind(&old_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
        }

        for g in groups {
            if protected_group_ids.contains(&g.group_id) {
                continue;
            }
            let id = Uuid::new_v4().to_string();
            let members_json = json!(g.member_device_ids);
            sqlx::query(
                "INSERT INTO cloud_engine_groups (
                    id, engine_id, user_uuid_id, group_id, name, description, member_device_ids_json, is_active, updated_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT(engine_id, group_id) DO UPDATE SET
                    name = excluded.name,
                    description = excluded.description,
                    member_device_ids_json = excluded.member_device_ids_json,
                    is_active = excluded.is_active,
                    updated_at = excluded.updated_at",
            )
            .bind(id)
            .bind(engine_id)
            .bind(user_uuid_id)
            .bind(&g.group_id)
            .bind(&g.name)
            .bind(&g.description)
            .bind(members_json)
            .bind(g.is_active)
            .bind(ts)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn insert_engine_stats(
        pool: &PgPool,
        engine_id: &str,
        user_uuid_id: &str,
        stats: &CloudStatsReport,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let id = Uuid::new_v4().to_string();
        let ts = parse_pg_ts(now)?;
        sqlx::query(
            "INSERT INTO cloud_engine_stats (
                id, engine_id, user_uuid_id, cpu_percent, memory_used_mb, memory_total_mb,
                active_devices, online_devices, queued_runs, running_runs, metrics_json, captured_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(id)
        .bind(engine_id)
        .bind(user_uuid_id)
        .bind(stats.cpu_percent)
        .bind(stats.memory_used_mb)
        .bind(stats.memory_total_mb)
        .bind(stats.active_devices)
        .bind(stats.online_devices)
        .bind(stats.queued_runs)
        .bind(stats.running_runs)
        .bind(normalize_json_object(stats.metrics.clone()))
        .bind(ts)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn fetch_local_enrollment(
        pool: &PgPool,
    ) -> Result<Option<LocalEnrollmentRow>, CloudServiceError> {
        let row = sqlx::query(
            "SELECT engine_id, engine_name, user_uuid_id, cloud_base_url, enrollment_status, communication_status, engine_token, disconnected_by, disconnected_at, last_heartbeat_at, last_sync_at, last_error_code, last_error_text
             FROM cloud_enrollment
             ORDER BY updated_at DESC
             LIMIT 1",
        )
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        Ok(row.as_ref().map(map_local_row))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn save_local_enrollment(
        pool: &PgPool,
        engine_id: &str,
        engine_name: Option<&str>,
        user_uuid_id: Option<&str>,
        cloud_base_url: &str,
        engine_token: &str,
        token_hash: &str,
        enrollment_status: &str,
        communication_status: &str,
        now: &str,
    ) -> Result<LocalEnrollmentRow, CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        let mut tx = pool.begin().await.map_err(db_err)?;
        sqlx::query("DELETE FROM cloud_enrollment WHERE engine_id != $1")
            .bind(engine_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

        let id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO cloud_enrollment (
                id, user_uuid_id, engine_id, engine_name, cloud_base_url, enrollment_status,
                communication_status, token_hash, engine_token_hash, engine_token,
                disconnected_by, disconnected_at, last_error_code, last_error_text,
                last_sync_at, metadata_json, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8, $9, NULL, NULL, NULL, NULL, $10, '{}'::jsonb, $10, $10)
             ON CONFLICT(engine_id) DO UPDATE SET
                user_uuid_id = COALESCE(excluded.user_uuid_id, cloud_enrollment.user_uuid_id),
                engine_name = COALESCE(excluded.engine_name, cloud_enrollment.engine_name),
                cloud_base_url = excluded.cloud_base_url,
                enrollment_status = excluded.enrollment_status,
                communication_status = excluded.communication_status,
                token_hash = excluded.token_hash,
                engine_token_hash = excluded.engine_token_hash,
                engine_token = excluded.engine_token,
                disconnected_by = NULL,
                disconnected_at = NULL,
                last_error_code = NULL,
                last_error_text = NULL,
                last_sync_at = excluded.last_sync_at,
                updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(user_uuid_id)
        .bind(engine_id)
        .bind(engine_name)
        .bind(cloud_base_url)
        .bind(enrollment_status)
        .bind(communication_status)
        .bind(token_hash)
        .bind(engine_token)
        .bind(ts)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;
        fetch_local_enrollment(pool)
            .await?
            .ok_or_else(|| CloudServiceError::Internal {
                text: "Local cloud enrollment row vanished after save.".to_owned(),
            })
    }

    pub(super) async fn mark_local_disconnected(
        pool: &PgPool,
        engine_id: &str,
        disconnected_by: &str,
        error_code: Option<&str>,
        error_text: Option<&str>,
        now: &str,
    ) -> Result<LocalEnrollmentRow, CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        sqlx::query(
            "UPDATE cloud_enrollment
             SET enrollment_status = 'disconnected',
                 communication_status = 'disconnected',
                 disconnected_by = $1,
                 disconnected_at = $2,
                 engine_token = NULL,
                 engine_token_hash = NULL,
                 token_hash = NULL,
                 last_error_code = $3,
                 last_error_text = $4,
                 updated_at = $2
             WHERE engine_id = $5",
        )
        .bind(disconnected_by)
        .bind(ts)
        .bind(error_code)
        .bind(error_text)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;

        fetch_local_enrollment(pool)
            .await?
            .ok_or_else(|| CloudServiceError::NotFound {
                code: "enrollment_not_found",
                text: "Local cloud enrollment was not found.".to_owned(),
            })
    }

    pub(super) async fn mark_local_sync_success(
        pool: &PgPool,
        engine_id: &str,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        sqlx::query(
            "UPDATE cloud_enrollment
             SET communication_status = 'connected',
                 last_heartbeat_at = $1,
                 last_sync_at = $1,
                 last_error_code = NULL,
                 last_error_text = NULL,
                 updated_at = $1
             WHERE engine_id = $2 AND enrollment_status = 'enrolled'",
        )
        .bind(ts)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub(super) async fn mark_local_communication_failed(
        pool: &PgPool,
        engine_id: &str,
        code: &str,
        text: &str,
        now: &str,
    ) -> Result<(), CloudServiceError> {
        let ts = parse_pg_ts(now)?;
        sqlx::query(
            "UPDATE cloud_enrollment
             SET communication_status = 'communication_failed',
                 last_error_code = $1,
                 last_error_text = $2,
                 updated_at = $3
             WHERE engine_id = $4 AND enrollment_status = 'enrolled'",
        )
        .bind(code)
        .bind(text)
        .bind(ts)
        .bind(engine_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
