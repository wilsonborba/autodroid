use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::HeaderMap;
use axum::routing::{get, patch, post, put};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::core::logs::{self, Redactor};
use crate::core::response::{ApiError, ApiResponse};
use crate::core::utils::extract_user_uuid;
use crate::domain::models::{
    AllocationPolicyUpdateResponse, AnswerDecisionRequest, CloudCommandAcceptedResponse,
    CloudCommandView, CloudEngineDecisionView, CloudEngineDeviceView, CloudEngineGroupView,
    CloudEngineRunView, CloudEngineStatsView, CloudEngineView, CloudHeartbeatRequest,
    CloudPauseRunRequest, CloudResumeRunRequest, CommandResultRequest, CreateDeviceGroupRequest,
    CreateRunRequest, DecisionAnsweredResponse, DecisionsListQuery, DeleteEngineResponse,
    DeviceGroupDeleteResponse, DeviceGroupMutationResponse, EngineDisconnectRequest,
    EnrollEngineRequest, EnrollEngineResponse, HeartbeatResponseData, QueueControlResponse,
    RunControlResponse, RunCreatedResponse, UpdateDeviceGroupRequest,
};
use crate::domain::services::{CloudService, store_validated_observation_in_couchdb};
use crate::presentation::api::{AppState, base_routes, fallback_not_found};

pub fn router(state: AppState) -> Router {
    base_routes()
        .route("/me/engines/enroll", post(enroll_engine_handler))
        .route("/me/engines", get(list_engines_handler))
        .route(
            "/me/engines/{engine_id}",
            get(get_engine_handler).delete(delete_engine_handler),
        )
        .route(
            "/me/engines/{engine_id}/disconnect",
            post(owner_disconnect_engine_handler),
        )
        .route("/me/engines/{engine_id}/stats", get(engine_stats_handler))
        .route(
            "/me/engines/{engine_id}/devices",
            get(list_engine_devices_handler),
        )
        .route(
            "/me/engines/{engine_id}/devices/discover",
            post(discover_devices_handler),
        )
        .route(
            "/me/engines/{engine_id}/devices/pair-wifi",
            post(pair_wifi_handler),
        )
        .route(
            "/me/engines/{engine_id}/devices/connect-wifi",
            post(connect_wifi_handler),
        )
        .route(
            "/me/engines/{engine_id}/devices/{device_id}/confirm-identity",
            post(confirm_device_identity_handler),
        )
        .route(
            "/me/engines/{engine_id}/devices/{device_id}/actions",
            post(device_action_handler),
        )
        .route(
            "/me/engines/{engine_id}/emulators",
            get(list_emulators_handler),
        )
        .route(
            "/me/engines/{engine_id}/emulators/{avd}/start",
            post(start_emulator_handler),
        )
        .route(
            "/me/engines/{engine_id}/emulators/{avd}/stop",
            post(stop_emulator_handler),
        )
        .route(
            "/me/engines/{engine_id}/host/capacity",
            get(host_capacity_handler),
        )
        .route(
            "/me/engines/{engine_id}/flows",
            get(list_flows_handler).post(create_flow_handler),
        )
        .route(
            "/me/engines/{engine_id}/flows/{flow_id}",
            get(get_flow_handler)
                .patch(update_flow_handler)
                .delete(delete_flow_handler),
        )
        .route(
            "/me/engines/{engine_id}/flows/{flow_id}/execute",
            post(execute_flow_handler),
        )
        .route(
            "/me/engines/{engine_id}/flows/compose/plan",
            post(compose_plan_handler),
        )
        .route(
            "/me/engines/{engine_id}/flows/execute",
            post(compose_execute_handler),
        )
        .route(
            "/me/engines/{engine_id}/steps",
            get(list_steps_handler).post(create_step_handler),
        )
        .route(
            "/me/engines/{engine_id}/steps/{step_id}",
            axum::routing::delete(delete_step_handler),
        )
        .route(
            "/me/engines/{engine_id}/routes/plan",
            post(plan_route_handler),
        )
        .route(
            "/me/engines/{engine_id}/routes/navigate",
            post(navigate_route_handler),
        )
        .route(
            "/me/engines/{engine_id}/routes/benchmark",
            post(benchmark_routes_handler),
        )
        .route("/me/engines/{engine_id}/screens", get(list_screens_handler))
        .route(
            "/me/engines/{engine_id}/transitions",
            get(list_transitions_handler),
        )
        .route(
            "/me/engines/{engine_id}/observations",
            get(list_observations_handler),
        )
        .route(
            "/me/engines/{engine_id}/allocation-policy",
            put(update_allocation_policy_handler),
        )
        .route(
            "/me/engines/{engine_id}/device-groups",
            get(list_device_groups_handler).post(create_device_group_handler),
        )
        .route(
            "/me/engines/{engine_id}/device-groups/{group_id}",
            patch(update_device_group_handler).delete(delete_device_group_handler),
        )
        .route(
            "/me/engines/{engine_id}/device-groups/{group_id}/members/{device_id}",
            post(add_device_group_member_handler).delete(remove_device_group_member_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs",
            get(list_engine_runs_handler).post(create_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}",
            get(get_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/progress",
            get(get_engine_run_progress_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/steps",
            get(get_engine_run_steps_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/events",
            get(get_engine_run_events_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/priority",
            patch(reprioritize_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/sign-in",
            post(sign_in_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/pause",
            post(pause_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/resume",
            post(resume_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/cancel",
            post(cancel_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/force-stop",
            post(force_stop_engine_run_handler),
        )
        .route(
            "/me/engines/{engine_id}/queue/stop",
            post(stop_engine_queue_handler),
        )
        .route(
            "/me/engines/{engine_id}/queue/resume",
            post(resume_engine_queue_handler),
        )
        .route(
            "/me/engines/{engine_id}/queue/settings",
            patch(update_queue_settings_handler),
        )
        .route(
            "/me/engines/{engine_id}/decisions",
            get(list_engine_decisions_handler),
        )
        .route(
            "/me/engines/{engine_id}/runs/{run_id}/decisions/{decision_id}/answer",
            post(answer_decision_handler),
        )
        .route(
            "/me/engines/{engine_id}/input-sets",
            get(list_input_sets_handler).post(create_input_set_handler),
        )
        .route(
            "/me/engines/{engine_id}/input-sets/{input_set_id}",
            patch(update_input_set_handler).delete(delete_input_set_handler),
        )
        .route(
            "/me/engines/{engine_id}/feedback",
            post(submit_feedback_handler),
        )
        .route(
            "/me/engines/{engine_id}/commands/{command_id}",
            get(get_engine_command_handler),
        )
        .route(
            "/engines/{engine_id}/heartbeat",
            post(engine_heartbeat_handler),
        )
        .route(
            "/engines/{engine_id}/commands/{command_id}/result",
            post(engine_command_result_handler),
        )
        .route(
            "/engines/{engine_id}/disconnect",
            post(engine_disconnect_handler),
        )
        .fallback(fallback_not_found)
        .with_state(state)
}

pub struct CloudJson<T>(pub T);

impl<S, T> FromRequest<S> for CloudJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|err| ApiError::bad_request("invalid_body", err.to_string()))?;
        let value = serde_json::from_slice::<T>(&bytes).map_err(|err| {
            ApiError::unprocessable_entity("validation_error", format!("Invalid JSON body: {err}"))
        })?;
        Ok(Self(value))
    }
}

pub struct OptionalCloudJson<T>(pub Option<T>);

impl<S, T> FromRequest<S> for OptionalCloudJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|err| ApiError::bad_request("invalid_body", err.to_string()))?;
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(Self(None));
        }
        let value = serde_json::from_slice::<T>(&bytes).map_err(|err| {
            ApiError::unprocessable_entity("validation_error", format!("Invalid JSON body: {err}"))
        })?;
        Ok(Self(Some(value)))
    }
}

fn cloud_service(state: &AppState) -> CloudService {
    CloudService::new(state.system.db().clone())
}

fn require_user_uuid(headers: &HeaderMap) -> Result<String, ApiError> {
    extract_user_uuid(headers).ok_or_else(|| {
        ApiError::unauthorized("unauthorized", "Missing x-uuid owner identity header.")
    })
}

fn require_bearer_token(headers: &HeaderMap) -> Result<String, ApiError> {
    let raw = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            ApiError::unauthorized("unauthorized", "Engine bearer token is required.")
        })?;
    let (scheme, token) = raw.split_once(' ').ok_or_else(|| {
        ApiError::unauthorized(
            "unauthorized",
            "Authorization header must use Bearer token.",
        )
    })?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(ApiError::unauthorized(
            "unauthorized",
            "Authorization header must use a non-empty Bearer token.",
        ));
    }
    Ok(token.to_owned())
}

async fn enroll_engine_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    CloudJson(req): CloudJson<EnrollEngineRequest>,
) -> Result<ApiResponse<EnrollEngineResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enroll_engine(&user_uuid_id, req)
        .await?;
    Ok(ApiResponse::created(
        "engine_enrolled",
        "Engine enrolled in AutoDroid cloud.",
        data,
    ))
}

async fn list_engines_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<ApiResponse<Vec<CloudEngineView>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state).list_engines(&user_uuid_id).await?;
    Ok(ApiResponse::ok(
        "engines_listed",
        "Owned AutoDroid engines retrieved.",
        data,
    ))
}

async fn get_engine_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<CloudEngineView>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_retrieved",
        "AutoDroid engine details retrieved.",
        data,
    ))
}

async fn delete_engine_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<DeleteEngineResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .delete_engine(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_deleted",
        "AutoDroid engine revoked and deleted.",
        data,
    ))
}

async fn owner_disconnect_engine_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<CloudEngineView>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .disconnect_engine_by_owner(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_disconnected",
        "AutoDroid engine disconnected; local re-enrollment is required to resume cloud management.",
        data,
    ))
}

async fn engine_stats_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<CloudEngineStatsView>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_stats(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_stats_retrieved",
        "AutoDroid engine statistics retrieved.",
        data,
    ))
}

async fn list_engine_devices_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<CloudEngineDeviceView>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .list_engine_devices(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_devices_listed",
        "AutoDroid engine devices retrieved.",
        data,
    ))
}

async fn update_allocation_policy_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(policy): CloudJson<Value>,
) -> Result<ApiResponse<AllocationPolicyUpdateResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .update_allocation_policy(&user_uuid_id, &engine_id, policy)
        .await?;
    Ok(ApiResponse::ok(
        "allocation_policy_updated",
        "Allocation policy updated and queued for engine dispatch.",
        data,
    ))
}

async fn list_device_groups_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<CloudEngineGroupView>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .list_device_groups(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "device_groups_listed",
        "Device groups retrieved.",
        data,
    ))
}

async fn create_device_group_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(req): CloudJson<CreateDeviceGroupRequest>,
) -> Result<ApiResponse<DeviceGroupMutationResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .create_device_group(&user_uuid_id, &engine_id, req)
        .await?;
    Ok(ApiResponse::created(
        "device_group_created",
        "Device group created and queued for engine dispatch.",
        data,
    ))
}

async fn update_device_group_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, group_id)): Path<(String, String)>,
    CloudJson(req): CloudJson<UpdateDeviceGroupRequest>,
) -> Result<ApiResponse<DeviceGroupMutationResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .update_device_group(&user_uuid_id, &engine_id, &group_id, req)
        .await?;
    Ok(ApiResponse::ok(
        "device_group_updated",
        "Device group updated and queued for engine dispatch.",
        data,
    ))
}

async fn delete_device_group_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, group_id)): Path<(String, String)>,
) -> Result<ApiResponse<DeviceGroupDeleteResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .delete_device_group(&user_uuid_id, &engine_id, &group_id)
        .await?;
    Ok(ApiResponse::ok(
        "device_group_deleted",
        "Device group deleted and queued for engine dispatch.",
        data,
    ))
}

async fn add_device_group_member_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, group_id, device_id)): Path<(String, String, String)>,
) -> Result<ApiResponse<DeviceGroupMutationResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .add_device_group_member(&user_uuid_id, &engine_id, &group_id, &device_id)
        .await?;
    Ok(ApiResponse::ok(
        "device_group_member_added",
        "Device added to group and queued for engine dispatch.",
        data,
    ))
}

async fn remove_device_group_member_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, group_id, device_id)): Path<(String, String, String)>,
) -> Result<ApiResponse<DeviceGroupMutationResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .remove_device_group_member(&user_uuid_id, &engine_id, &group_id, &device_id)
        .await?;
    Ok(ApiResponse::ok(
        "device_group_member_removed",
        "Device removed from group and queued for engine dispatch.",
        data,
    ))
}

async fn list_engine_runs_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<CloudEngineRunView>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .list_engine_runs(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_runs_listed",
        "Engine runs retrieved.",
        data,
    ))
}

async fn create_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(req): CloudJson<CreateRunRequest>,
) -> Result<ApiResponse<RunCreatedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .create_engine_run(&user_uuid_id, &engine_id, req)
        .await?;
    Ok(ApiResponse::created(
        "engine_run_created",
        "Automation run queued for engine dispatch.",
        data,
    ))
}

async fn get_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
) -> Result<ApiResponse<CloudEngineRunView>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_run(&user_uuid_id, &engine_id, &run_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_run_retrieved",
        "Engine run details retrieved.",
        data,
    ))
}

async fn pause_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
    OptionalCloudJson(req): OptionalCloudJson<CloudPauseRunRequest>,
) -> Result<ApiResponse<RunControlResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .pause_engine_run(&user_uuid_id, &engine_id, &run_id, req.unwrap_or_default())
        .await?;
    Ok(ApiResponse::ok(
        "run_pause_queued",
        "Run pause command queued for engine dispatch.",
        data,
    ))
}

async fn resume_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
    OptionalCloudJson(req): OptionalCloudJson<CloudResumeRunRequest>,
) -> Result<ApiResponse<RunControlResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .resume_engine_run(&user_uuid_id, &engine_id, &run_id, req.unwrap_or_default())
        .await?;
    Ok(ApiResponse::ok(
        "run_resume_queued",
        "Run resume command queued for engine dispatch.",
        data,
    ))
}

async fn cancel_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
) -> Result<ApiResponse<RunControlResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .control_engine_run(&user_uuid_id, &engine_id, &run_id, "cancel_run")
        .await?;
    Ok(ApiResponse::ok(
        "run_cancel_queued",
        "Run cancellation command queued for engine dispatch.",
        data,
    ))
}

async fn force_stop_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
) -> Result<ApiResponse<RunControlResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .control_engine_run(&user_uuid_id, &engine_id, &run_id, "force_stop_run")
        .await?;
    Ok(ApiResponse::ok(
        "run_force_stop_queued",
        "Run force-stop command queued for engine dispatch.",
        data,
    ))
}

async fn stop_engine_queue_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<QueueControlResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .stop_engine_queue(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_queue_stopped",
        "Engine queue stop command queued for dispatch.",
        data,
    ))
}

async fn resume_engine_queue_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<QueueControlResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .resume_engine_queue(&user_uuid_id, &engine_id)
        .await?;
    Ok(ApiResponse::ok(
        "engine_queue_resumed",
        "Engine queue resume command queued for dispatch.",
        data,
    ))
}

async fn list_engine_decisions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    Query(query): Query<DecisionsListQuery>,
) -> Result<ApiResponse<Vec<CloudEngineDecisionView>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .list_engine_decisions(&user_uuid_id, &engine_id, query.status.as_deref())
        .await?;
    Ok(ApiResponse::ok(
        "engine_decisions_listed",
        "Engine decisions retrieved.",
        data,
    ))
}

async fn answer_decision_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id, decision_id)): Path<(String, String, String)>,
    CloudJson(req): CloudJson<AnswerDecisionRequest>,
) -> Result<ApiResponse<DecisionAnsweredResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .answer_decision(&user_uuid_id, &engine_id, &run_id, &decision_id, req)
        .await?;
    Ok(ApiResponse::ok(
        "decision_answered",
        "Decision answer recorded and queued for engine dispatch.",
        data,
    ))
}

async fn engine_heartbeat_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    OptionalCloudJson(req): OptionalCloudJson<CloudHeartbeatRequest>,
) -> Result<ApiResponse<HeartbeatResponseData>, ApiError> {
    let token = require_bearer_token(&headers)?;
    let heartbeat = req.unwrap_or_default();
    let mirror_observations: Vec<Value> = heartbeat
        .catalog
        .as_ref()
        .map(|cat| cat.observations.clone())
        .unwrap_or_default();
    let data = cloud_service(&state)
        .ingest_heartbeat(&engine_id, &token, heartbeat)
        .await?;

    if let Some(couch) = state.system.remote().couchdb.clone()
        && !mirror_observations.is_empty()
    {
        let redactor = Redactor::from_settings(state.system.settings());
        for (idx, obs) in mirror_observations.iter().take(20).enumerate() {
            let obs_id = obs
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("idx-{idx}"));
            if let Err(err) = store_validated_observation_in_couchdb(
                state.system.db(),
                &couch,
                &engine_id,
                &obs_id,
                obs,
            )
            .await
            {
                let safe_reason = redactor.clean(&err.to_string());
                logs::error(
                    "cloud.couchdb_guardrail",
                    &format!(
                        "Observation '{obs_id}' for engine '{engine_id}' rejected or failed CouchDB guardrail: {safe_reason}"
                    ),
                );
                return Err(
                    ApiError::new(err.status_code(), err.error_code(), safe_reason)
                        .with_details(err.details()),
                );
            }
        }
    }

    Ok(ApiResponse::ok(
        "heartbeat_accepted",
        "Engine heartbeat processed.",
        data,
    ))
}

async fn engine_command_result_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, command_id)): Path<(String, String)>,
    CloudJson(req): CloudJson<CommandResultRequest>,
) -> Result<ApiResponse<CloudCommandView>, ApiError> {
    let token = require_bearer_token(&headers)?;
    let data = cloud_service(&state)
        .record_command_result(&engine_id, &command_id, &token, req)
        .await?;
    Ok(ApiResponse::ok(
        "command_result_recorded",
        "Command execution result recorded.",
        data,
    ))
}

async fn engine_disconnect_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    OptionalCloudJson(req): OptionalCloudJson<EngineDisconnectRequest>,
) -> Result<ApiResponse<CloudEngineView>, ApiError> {
    let token = require_bearer_token(&headers)?;
    let data = cloud_service(&state)
        .disconnect_engine_by_engine(&engine_id, &token, req.unwrap_or_default())
        .await?;
    Ok(ApiResponse::ok(
        "engine_disconnected",
        "Engine disconnect recorded.",
        data,
    ))
}

fn merge_object_field(mut payload: Value, key: &str, value: String) -> Result<Value, ApiError> {
    let obj = payload.as_object_mut().ok_or_else(|| {
        ApiError::unprocessable_entity("validation_error", "Request body must be a JSON object.")
    })?;
    obj.insert(key.to_owned(), Value::String(value));
    Ok(payload)
}

async fn discover_devices_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "discover_devices",
            serde_json::json!({}),
        )
        .await?;
    Ok(ApiResponse::ok(
        "device_discover_queued",
        "Device discovery command queued for engine dispatch.",
        data,
    ))
}

async fn pair_wifi_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "pair_wifi", payload)
        .await?;
    Ok(ApiResponse::ok(
        "pair_wifi_queued",
        "Wi-Fi pairing command queued for engine dispatch.",
        data,
    ))
}

async fn connect_wifi_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "connect_wifi", payload)
        .await?;
    Ok(ApiResponse::ok(
        "connect_wifi_queued",
        "Wi-Fi connect command queued for engine dispatch.",
        data,
    ))
}

async fn confirm_device_identity_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, device_id)): Path<(String, String)>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let payload = merge_object_field(payload, "device_id", device_id)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "confirm_device_identity",
            payload,
        )
        .await?;
    Ok(ApiResponse::ok(
        "device_identity_confirm_queued",
        "Device identity confirmation command queued for engine dispatch.",
        data,
    ))
}

async fn device_action_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, device_id)): Path<(String, String)>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let payload = merge_object_field(payload, "device_id", device_id)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "execute_device_action", payload)
        .await?;
    Ok(ApiResponse::ok(
        "device_action_queued",
        "Device action command queued for engine dispatch.",
        data,
    ))
}

async fn list_emulators_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Value>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_value(&user_uuid_id, &engine_id, "emulators")
        .await?;
    Ok(ApiResponse::ok(
        "emulators_listed",
        "Engine emulators retrieved.",
        data,
    ))
}

async fn start_emulator_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, avd)): Path<(String, String)>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "start_emulator",
            serde_json::json!({ "avd": avd }),
        )
        .await?;
    Ok(ApiResponse::ok(
        "emulator_start_queued",
        "Emulator start command queued for engine dispatch.",
        data,
    ))
}

async fn stop_emulator_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, avd)): Path<(String, String)>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "stop_emulator",
            serde_json::json!({ "avd": avd }),
        )
        .await?;
    Ok(ApiResponse::ok(
        "emulator_stop_queued",
        "Emulator stop command queued for engine dispatch.",
        data,
    ))
}

async fn host_capacity_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Value>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_value(&user_uuid_id, &engine_id, "host_capacity")
        .await?;
    Ok(ApiResponse::ok(
        "host_capacity_retrieved",
        "Engine host capacity retrieved.",
        data,
    ))
}

async fn list_flows_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_list(&user_uuid_id, &engine_id, "flows")
        .await?;
    Ok(ApiResponse::ok(
        "flows_listed",
        "Engine flows retrieved.",
        data,
    ))
}

async fn create_flow_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "create_flow", payload)
        .await?;
    Ok(ApiResponse::created(
        "flow_create_queued",
        "Flow creation command queued for engine dispatch.",
        data,
    ))
}

async fn get_flow_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, flow_id)): Path<(String, String)>,
) -> Result<ApiResponse<Value>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_flow(&user_uuid_id, &engine_id, &flow_id)
        .await?;
    Ok(ApiResponse::ok(
        "flow_retrieved",
        "Engine flow retrieved.",
        data,
    ))
}

async fn update_flow_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, flow_id)): Path<(String, String)>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let payload = merge_object_field(payload, "flow_id", flow_id)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "update_flow", payload)
        .await?;
    Ok(ApiResponse::ok(
        "flow_update_queued",
        "Flow update command queued for engine dispatch.",
        data,
    ))
}

async fn delete_flow_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, flow_id)): Path<(String, String)>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "delete_flow",
            serde_json::json!({ "flow_id": flow_id }),
        )
        .await?;
    Ok(ApiResponse::ok(
        "flow_delete_queued",
        "Flow deletion command queued for engine dispatch.",
        data,
    ))
}

async fn execute_flow_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, flow_id)): Path<(String, String)>,
    OptionalCloudJson(payload): OptionalCloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let payload = merge_object_field(
        payload.unwrap_or_else(|| serde_json::json!({})),
        "flow_id",
        flow_id,
    )?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "execute_flow", payload)
        .await?;
    Ok(ApiResponse::ok(
        "flow_execute_queued",
        "Flow execution command queued for engine dispatch.",
        data,
    ))
}

async fn compose_plan_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "plan_composed_flows", payload)
        .await?;
    Ok(ApiResponse::ok(
        "compose_plan_queued",
        "Composed flow planning command queued for engine dispatch.",
        data,
    ))
}

async fn compose_execute_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "execute_composed_flows", payload)
        .await?;
    Ok(ApiResponse::ok(
        "composed_flows_execute_queued",
        "Composed flow execution command queued for engine dispatch.",
        data,
    ))
}

async fn list_steps_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_list(&user_uuid_id, &engine_id, "steps")
        .await?;
    Ok(ApiResponse::ok(
        "steps_listed",
        "Engine shared steps retrieved.",
        data,
    ))
}

async fn create_step_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "create_step", payload)
        .await?;
    Ok(ApiResponse::created(
        "step_create_queued",
        "Shared step creation command queued for engine dispatch.",
        data,
    ))
}

async fn delete_step_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, step_id)): Path<(String, String)>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "delete_step",
            serde_json::json!({ "step_id": step_id }),
        )
        .await?;
    Ok(ApiResponse::ok(
        "step_delete_queued",
        "Shared step deletion command queued for engine dispatch.",
        data,
    ))
}

async fn plan_route_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "plan_route", payload)
        .await?;
    Ok(ApiResponse::ok(
        "route_plan_queued",
        "Route planning command queued for engine dispatch.",
        data,
    ))
}

async fn navigate_route_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "navigate_route", payload)
        .await?;
    Ok(ApiResponse::ok(
        "route_navigate_queued",
        "Route navigation command queued for engine dispatch.",
        data,
    ))
}

async fn benchmark_routes_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    OptionalCloudJson(payload): OptionalCloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "benchmark_routes",
            payload.unwrap_or_else(|| serde_json::json!({})),
        )
        .await?;
    Ok(ApiResponse::ok(
        "route_benchmark_queued",
        "Route benchmark command queued for engine dispatch.",
        data,
    ))
}

async fn list_screens_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_list(&user_uuid_id, &engine_id, "screens")
        .await?;
    Ok(ApiResponse::ok(
        "screens_listed",
        "Engine recorded screens retrieved.",
        data,
    ))
}

async fn list_transitions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_list(&user_uuid_id, &engine_id, "transitions")
        .await?;
    Ok(ApiResponse::ok(
        "transitions_listed",
        "Engine recorded transitions retrieved.",
        data,
    ))
}

async fn list_observations_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_list(&user_uuid_id, &engine_id, "observations")
        .await?;
    Ok(ApiResponse::ok(
        "observations_listed",
        "Engine action observations retrieved.",
        data,
    ))
}

async fn get_engine_run_progress_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
) -> Result<ApiResponse<Value>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_run_progress(&user_uuid_id, &engine_id, &run_id)
        .await?;
    Ok(ApiResponse::ok(
        "run_progress_retrieved",
        "Engine run progress retrieved.",
        data,
    ))
}

async fn get_engine_run_steps_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_run_steps(&user_uuid_id, &engine_id, &run_id)
        .await?;
    Ok(ApiResponse::ok(
        "run_steps_retrieved",
        "Engine run steps retrieved.",
        data,
    ))
}

async fn get_engine_run_events_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_run_events(&user_uuid_id, &engine_id, &run_id)
        .await?;
    Ok(ApiResponse::ok(
        "run_events_retrieved",
        "Engine run events retrieved.",
        data,
    ))
}

async fn reprioritize_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_run_command(
            &user_uuid_id,
            &engine_id,
            &run_id,
            "reprioritize_run",
            payload,
        )
        .await?;
    Ok(ApiResponse::ok(
        "run_reprioritize_queued",
        "Run reprioritization command queued for engine dispatch.",
        data,
    ))
}

async fn sign_in_engine_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, run_id)): Path<(String, String)>,
    OptionalCloudJson(payload): OptionalCloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_run_command(
            &user_uuid_id,
            &engine_id,
            &run_id,
            "pause_for_sign_in",
            payload.unwrap_or_else(|| serde_json::json!({})),
        )
        .await?;
    Ok(ApiResponse::ok(
        "run_sign_in_queued",
        "Sign-in takeover command queued for engine dispatch.",
        data,
    ))
}

async fn update_queue_settings_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "update_queue_settings", payload)
        .await?;
    Ok(ApiResponse::ok(
        "queue_settings_update_queued",
        "Queue settings update command queued for engine dispatch.",
        data,
    ))
}

async fn list_input_sets_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
) -> Result<ApiResponse<Vec<Value>>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_catalog_list(&user_uuid_id, &engine_id, "input_sets")
        .await?;
    Ok(ApiResponse::ok(
        "input_sets_listed",
        "Engine input sets retrieved.",
        data,
    ))
}

async fn create_input_set_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "create_input_set", payload)
        .await?;
    Ok(ApiResponse::created(
        "input_set_create_queued",
        "Input set creation command queued for engine dispatch.",
        data,
    ))
}

async fn update_input_set_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, input_set_id)): Path<(String, String)>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let payload = merge_object_field(payload, "input_set_id", input_set_id)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "update_input_set", payload)
        .await?;
    Ok(ApiResponse::ok(
        "input_set_update_queued",
        "Input set update command queued for engine dispatch.",
        data,
    ))
}

async fn delete_input_set_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, input_set_id)): Path<(String, String)>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(
            &user_uuid_id,
            &engine_id,
            "delete_input_set",
            serde_json::json!({ "input_set_id": input_set_id }),
        )
        .await?;
    Ok(ApiResponse::ok(
        "input_set_delete_queued",
        "Input set deletion command queued for engine dispatch.",
        data,
    ))
}

async fn submit_feedback_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(engine_id): Path<String>,
    CloudJson(payload): CloudJson<Value>,
) -> Result<ApiResponse<CloudCommandAcceptedResponse>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .enqueue_engine_command(&user_uuid_id, &engine_id, "submit_feedback", payload)
        .await?;
    Ok(ApiResponse::created(
        "feedback_submit_queued",
        "Feedback submission command queued for engine dispatch.",
        data,
    ))
}

async fn get_engine_command_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((engine_id, command_id)): Path<(String, String)>,
) -> Result<ApiResponse<CloudCommandView>, ApiError> {
    let user_uuid_id = require_user_uuid(&headers)?;
    let data = cloud_service(&state)
        .get_engine_command(&user_uuid_id, &engine_id, &command_id)
        .await?;
    Ok(ApiResponse::ok(
        "command_retrieved",
        "Cloud command status retrieved.",
        data,
    ))
}
