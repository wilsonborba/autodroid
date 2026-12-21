use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;

use crate::core::logs::Redactor;
use crate::core::response::{ApiError, ApiResponse};
use crate::domain::models::{
    ActionObservation, ActionOutcomeKind, BenchmarkComparisonResult, BenchmarkTaskSpec,
    ComposeRunPlan, ComposeRunRequest, CreateFlowRequest, CreateSharedStepRequest,
    ExecuteFlowRequest, ExecutedStepOutcome, NavigateRouteRequest, RecordObservationResult,
    RecordedScreen, RecordedTransition, RoutePlanRequest, RoutePlanResult, SavedFlow, ScreenMatch,
    ScreenObservation, ScreenSnapshot, SharedStep, SingleActionRequest,
    SingleRequestExecutionResult, UpdateFlowRequest, UpdateSharedStepRequest,
};
use crate::domain::services::{
    AdbDeviceDriver, FlowError, FlowService, PlannerError, RecordingError, RecordingService,
    compute_screen_fingerprint, match_screen, run_planner_benchmark,
};
use crate::presentation::api::AppState;

fn extract_user_uuid(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-uuid")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn flow_service(state: &AppState) -> FlowService {
    let redactor = Redactor::from_settings(state.system.settings());
    FlowService::with_redactor(state.system.db().clone(), redactor)
}

fn recording_service(state: &AppState) -> RecordingService {
    let redactor = Redactor::from_settings(state.system.settings());
    RecordingService::with_redactor(state.system.db().clone(), redactor)
}

fn adb_driver(state: &AppState) -> AdbDeviceDriver {
    let redactor = Redactor::from_settings(state.system.settings());
    AdbDeviceDriver::new(state.devices.clone().with_redactor(redactor))
}

#[derive(Debug, Default, Deserialize)]
pub struct LookupQuery {
    #[serde(alias = "package_name")]
    pub app_package: Option<String>,
    pub q: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ScreenListQuery {
    #[serde(alias = "app_package")]
    pub package_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TransitionListQuery {
    #[serde(alias = "app_package")]
    pub package_name: Option<String>,
    pub from_screen_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ObservationListQuery {
    #[serde(alias = "app_package")]
    pub package_name: Option<String>,
    pub transition_id: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct BenchmarkRequest {
    pub seed: Option<u64>,
    #[serde(default)]
    pub tasks: Vec<BenchmarkTaskSpec>,
}

#[derive(Debug, serde::Serialize)]
pub struct SingleActionResponseData {
    pub observation: RecordObservationResult,
    pub step_outcome: ExecutedStepOutcome,
}

#[derive(Debug, serde::Serialize)]
pub struct ScreenMatchResponseData {
    pub fingerprint: String,
    pub structural_signature: String,
    pub matched: Option<ScreenMatch>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/flows", get(list_flows_handler).post(create_flow_handler))
        .route(
            "/flows/{flow_id}",
            get(get_flow_handler)
                .patch(update_flow_handler)
                .delete(delete_flow_handler),
        )
        .route("/flows/{flow_id}/execute", post(execute_flow_handler))
        .route("/flows/compose/plan", post(compose_plan_handler))
        .route("/flows/execute", post(compose_execute_handler))
        .route("/steps", get(list_steps_handler).post(create_step_handler))
        .route(
            "/steps/{step_id}",
            get(get_step_handler)
                .patch(update_step_handler)
                .delete(delete_step_handler),
        )
        .route("/routes/plan", post(plan_route_handler))
        .route("/routes/navigate", post(navigate_route_handler))
        .route("/routes/benchmark", post(benchmark_routes_handler))
        .route("/observations/record", post(record_observation_handler))
        .route("/observations", get(list_observations_handler))
        .route("/screens", get(list_screens_handler))
        .route("/screens/match", post(match_screen_handler))
        .route("/screens/{screen_id}", get(get_screen_handler))
        .route("/transitions", get(list_transitions_handler))
        .route(
            "/devices/{device_id}/recorded-actions",
            post(device_action_handler),
        )
}

fn map_recording_error(err: RecordingError) -> ApiError {
    match err {
        RecordingError::Validation(msg) => ApiError::bad_request("validation_error", msg),
        RecordingError::NotFound(msg) => ApiError::not_found("not_found", msg),
        RecordingError::Database(msg) => ApiError::internal("database_error", msg),
    }
}

fn map_planner_error(err: PlannerError) -> ApiError {
    match err {
        PlannerError::Validation(msg) => ApiError::bad_request("validation_error", msg),
        PlannerError::NoRouteFound {
            package_name,
            from,
            to,
        } => ApiError::not_found(
            "route_not_found_in_graph",
            format!("No route found from '{from}' to '{to}' in '{package_name}'."),
        ),
    }
}

fn map_flow_error(err: FlowError) -> ApiError {
    match err {
        FlowError::Validation(msg) => ApiError::bad_request("validation_error", msg),
        FlowError::MissingRequiredInputs {
            flow_id,
            flow_name,
            missing,
        } => {
            let details = json!({
                "flow_id": flow_id,
                "flow_name": flow_name,
                "missing_inputs": missing.iter().map(|m| json!({
                    "input_key": m.input_key,
                    "branch_name": m.branch_name,
                    "input_type": m.input_type,
                })).collect::<Vec<_>>(),
            });
            ApiError::unprocessable_entity(
                "missing_required_inputs",
                format!("Missing required inputs for flow '{flow_name}'."),
            )
            .with_details(details)
        }
        FlowError::NotFound(msg) => ApiError::not_found("not_found", msg),
        FlowError::Conflict(msg) => ApiError::conflict("conflict", msg),
        FlowError::Planner(p) => map_planner_error(p),
        FlowError::Recording(r) => map_recording_error(r),
        FlowError::Database(msg) => ApiError::internal("database_error", msg),
    }
}

async fn create_flow_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut payload): Json<CreateFlowRequest>,
) -> Result<ApiResponse<SavedFlow>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    let svc = flow_service(&state);
    let flow = svc.create_flow(&payload).await.map_err(map_flow_error)?;
    Ok(ApiResponse::created(
        "flow_created",
        "Saved flow created.",
        flow,
    ))
}

async fn list_flows_handler(
    State(state): State<AppState>,
    Query(query): Query<LookupQuery>,
) -> Result<ApiResponse<Vec<SavedFlow>>, ApiError> {
    let svc = flow_service(&state);
    let flows = svc
        .list_flows(query.app_package.as_deref(), query.q.as_deref())
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "flows_listed",
        "Saved flows retrieved.",
        flows,
    ))
}

async fn get_flow_handler(
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
) -> Result<ApiResponse<SavedFlow>, ApiError> {
    let svc = flow_service(&state);
    let flow = svc.get_flow(&flow_id).await.map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "flow_retrieved",
        "Saved flow retrieved.",
        flow,
    ))
}

async fn update_flow_handler(
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
    Json(payload): Json<UpdateFlowRequest>,
) -> Result<ApiResponse<SavedFlow>, ApiError> {
    let svc = flow_service(&state);
    let flow = svc
        .update_flow(&flow_id, &payload)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok("flow_updated", "Saved flow updated.", flow))
}

async fn delete_flow_handler(
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
) -> Result<ApiResponse<Value>, ApiError> {
    let svc = flow_service(&state);
    svc.delete_flow(&flow_id).await.map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "flow_deleted",
        "Saved flow deleted while preserving shared steps and observed history.",
        json!({ "flow_id": flow_id, "deleted": true }),
    ))
}

async fn create_step_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut payload): Json<CreateSharedStepRequest>,
) -> Result<ApiResponse<SharedStep>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    let svc = flow_service(&state);
    let step = svc
        .create_shared_step(&payload)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::created(
        "shared_step_created",
        "Shared step created.",
        step,
    ))
}

async fn list_steps_handler(
    State(state): State<AppState>,
    Query(query): Query<LookupQuery>,
) -> Result<ApiResponse<Vec<SharedStep>>, ApiError> {
    let svc = flow_service(&state);
    let steps = svc
        .list_shared_steps(query.app_package.as_deref(), query.q.as_deref())
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "shared_steps_listed",
        "Shared steps retrieved.",
        steps,
    ))
}

async fn get_step_handler(
    State(state): State<AppState>,
    Path(step_id): Path<String>,
) -> Result<ApiResponse<SharedStep>, ApiError> {
    let svc = flow_service(&state);
    let step = svc
        .get_shared_step(&step_id)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "shared_step_retrieved",
        "Shared step retrieved.",
        step,
    ))
}

async fn update_step_handler(
    State(state): State<AppState>,
    Path(step_id): Path<String>,
    Json(payload): Json<UpdateSharedStepRequest>,
) -> Result<ApiResponse<SharedStep>, ApiError> {
    let svc = flow_service(&state);
    let step = svc
        .update_shared_step(&step_id, &payload)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "shared_step_updated",
        "Shared step updated.",
        step,
    ))
}

async fn delete_step_handler(
    State(state): State<AppState>,
    Path(step_id): Path<String>,
) -> Result<ApiResponse<Value>, ApiError> {
    let svc = flow_service(&state);
    svc.delete_shared_step(&step_id)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "shared_step_deleted",
        "Shared step deleted.",
        json!({ "step_id": step_id, "deleted": true }),
    ))
}

async fn plan_route_handler(
    State(state): State<AppState>,
    Json(payload): Json<RoutePlanRequest>,
) -> Result<ApiResponse<RoutePlanResult>, ApiError> {
    let svc = flow_service(&state);
    let plan = svc.plan_route(&payload).await.map_err(map_flow_error)?;
    Ok(ApiResponse::ok("route_planned", "Route planned.", plan))
}

async fn navigate_route_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut payload): Json<NavigateRouteRequest>,
) -> Result<ApiResponse<SingleRequestExecutionResult>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    let svc = flow_service(&state);
    let driver = adb_driver(&state);
    let result = svc
        .navigate_route(&payload, &driver)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "route_navigated",
        "Local route navigation executed.",
        result,
    ))
}

async fn benchmark_routes_handler(
    Json(payload): Json<BenchmarkRequest>,
) -> Result<ApiResponse<BenchmarkComparisonResult>, ApiError> {
    let seed = payload.seed.unwrap_or(42);
    let tasks = if payload.tasks.is_empty() {
        default_benchmark_tasks()
    } else {
        payload.tasks
    };
    let result = run_planner_benchmark(&tasks, seed).map_err(map_planner_error)?;
    Ok(ApiResponse::ok(
        "planner_benchmark_completed",
        "Deterministic planner benchmark completed.",
        result,
    ))
}

async fn record_observation_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut payload): Json<ScreenObservation>,
) -> Result<ApiResponse<RecordObservationResult>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    // Only the action executor can attach an observation to an external run.
    // Existing callers may use an opaque correlation ID without creating a run.
    if let Some(id) = payload.run_id.as_deref() {
        use crate::domain::services::queue::{QueueError, QueueService};
        match QueueService::new(state.system.db().clone())
            .get_run(id)
            .await
        {
            Ok(run) if run.is_external => {
                return Err(ApiError::conflict(
                    "external_action_required",
                    "Use the device action endpoint to record an external run step.",
                ));
            }
            Ok(_) | Err(QueueError::NotFound { .. }) => {}
            Err(_) => {
                return Err(ApiError::internal(
                    "database_error",
                    "Could not check the observation run.",
                ));
            }
        }
    }
    let svc = recording_service(&state);
    let recorded = svc
        .record_observation(&payload)
        .await
        .map_err(map_recording_error)?;
    Ok(ApiResponse::created(
        "observation_recorded",
        "Action observation recorded.",
        recorded,
    ))
}

async fn list_observations_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    Query(query): Query<ObservationListQuery>,
) -> Result<ApiResponse<Vec<ActionObservation>>, ApiError> {
    let svc = recording_service(&state);
    let rows = svc
        .list_visible_observations(
            query.package_name.as_deref(),
            query.transition_id.as_deref(),
            query.limit.unwrap_or(100),
            super::authorize_local_engine(&state, &headers, peer.as_deref(), true).is_ok(),
            extract_user_uuid(&headers).as_deref(),
        )
        .await
        .map_err(map_recording_error)?;
    Ok(ApiResponse::ok(
        "observations_listed",
        "Action observations retrieved.",
        rows,
    ))
}

async fn list_screens_handler(
    State(state): State<AppState>,
    Query(query): Query<ScreenListQuery>,
) -> Result<ApiResponse<Vec<RecordedScreen>>, ApiError> {
    let svc = recording_service(&state);
    let screens = svc
        .list_screens(query.package_name.as_deref())
        .await
        .map_err(map_recording_error)?;
    Ok(ApiResponse::ok(
        "screens_listed",
        "Recorded screens retrieved.",
        screens,
    ))
}

async fn get_screen_handler(
    State(state): State<AppState>,
    Path(screen_id): Path<String>,
) -> Result<ApiResponse<RecordedScreen>, ApiError> {
    let svc = recording_service(&state);
    let screen = svc
        .get_screen(&screen_id)
        .await
        .map_err(map_recording_error)?
        .ok_or_else(|| {
            ApiError::not_found("not_found", format!("screen '{screen_id}' not found"))
        })?;
    Ok(ApiResponse::ok(
        "screen_retrieved",
        "Recorded screen retrieved.",
        screen,
    ))
}

async fn match_screen_handler(
    State(state): State<AppState>,
    Json(snapshot): Json<ScreenSnapshot>,
) -> Result<ApiResponse<ScreenMatchResponseData>, ApiError> {
    let svc = recording_service(&state);
    let candidates = svc
        .list_screens(Some(&snapshot.package_name))
        .await
        .map_err(map_recording_error)?;
    let (fingerprint, structural_signature) = compute_screen_fingerprint(&snapshot);
    let matched = match_screen(&snapshot, &candidates);
    Ok(ApiResponse::ok(
        "screen_matched",
        "Screen fingerprint computed and matched against recorded screens.",
        ScreenMatchResponseData {
            fingerprint,
            structural_signature,
            matched,
        },
    ))
}

async fn list_transitions_handler(
    State(state): State<AppState>,
    Query(query): Query<TransitionListQuery>,
) -> Result<ApiResponse<Vec<RecordedTransition>>, ApiError> {
    let svc = recording_service(&state);
    let transitions = svc
        .list_transitions(
            query.package_name.as_deref(),
            query.from_screen_id.as_deref(),
        )
        .await
        .map_err(map_recording_error)?;
    Ok(ApiResponse::ok(
        "transitions_listed",
        "Recorded transitions retrieved.",
        transitions,
    ))
}

async fn compose_plan_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut payload): Json<ComposeRunRequest>,
) -> Result<ApiResponse<ComposeRunPlan>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    let svc = flow_service(&state);
    let plan = svc
        .plan_composed_flows(&payload)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "compose_plan_ready",
        "Cross-app composed flow plan validated.",
        plan,
    ))
}

async fn compose_execute_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut payload): Json<ComposeRunRequest>,
) -> Result<ApiResponse<SingleRequestExecutionResult>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    let svc = flow_service(&state);
    let driver = adb_driver(&state);
    let result = svc
        .execute_composed_flows(&payload, &driver)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "composed_flows_executed",
        "Composed flows executed under a single run.",
        result,
    ))
}

async fn execute_flow_handler(
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
    headers: HeaderMap,
    Json(mut payload): Json<ExecuteFlowRequest>,
) -> Result<ApiResponse<SingleRequestExecutionResult>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    let svc = flow_service(&state);
    let driver = adb_driver(&state);
    let result = svc
        .execute_flow(&flow_id, &payload, &driver)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "flow_executed",
        "Saved flow executed locally.",
        result,
    ))
}

async fn device_action_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(mut payload): Json<SingleActionRequest>,
) -> Result<ApiResponse<SingleActionResponseData>, ApiError> {
    payload.user_uuid_id = extract_user_uuid(&headers);
    let svc = flow_service(&state);
    let driver = adb_driver(&state);
    let (observation, step_outcome) = svc
        .execute_single_action(&device_id, &payload, &driver)
        .await
        .map_err(map_flow_error)?;
    Ok(ApiResponse::ok(
        "device_action_executed",
        "Single device action executed and observed.",
        SingleActionResponseData {
            observation,
            step_outcome,
        },
    ))
}

fn default_benchmark_tasks() -> Vec<BenchmarkTaskSpec> {
    let now = chrono::Utc::now();
    let pkg = "com.example.shop";
    let transitions = vec![
        RecordedTransition {
            id: "shortcut-unreliable".to_owned(),
            user_uuid_id: None,
            package_name: pkg.to_owned(),
            from_screen_id: "home".to_owned(),
            to_screen_id: "checkout".to_owned(),
            action_type: "tap".to_owned(),
            selector: json!({ "id": "fast_checkout" }),
            is_dangerous: false,
            repeatable: true,
            is_relaunch: false,
            success_count: 40,
            failure_count: 60,
            unknown_count: 0,
            wrong_screen_count: 60,
            avg_duration_ms: 450,
            ewma_duration_ms: 450.0,
            recovery_ms_avg: 2500.0,
            last_app_version: Some("1.0.0".to_owned()),
            last_android_version: Some("14".to_owned()),
            last_device_id: Some("bench-dev".to_owned()),
            last_outcome_kind: Some(ActionOutcomeKind::ConfirmedArrival),
            last_used_at: Some(now),
            created_at: now,
            updated_at: now,
        },
        RecordedTransition {
            id: "reliable-step-1".to_owned(),
            user_uuid_id: None,
            package_name: pkg.to_owned(),
            from_screen_id: "home".to_owned(),
            to_screen_id: "cart".to_owned(),
            action_type: "tap".to_owned(),
            selector: json!({ "id": "open_cart" }),
            is_dangerous: false,
            repeatable: true,
            is_relaunch: false,
            success_count: 95,
            failure_count: 5,
            unknown_count: 0,
            wrong_screen_count: 5,
            avg_duration_ms: 600,
            ewma_duration_ms: 600.0,
            recovery_ms_avg: 500.0,
            last_app_version: Some("1.0.0".to_owned()),
            last_android_version: Some("14".to_owned()),
            last_device_id: Some("bench-dev".to_owned()),
            last_outcome_kind: Some(ActionOutcomeKind::ConfirmedArrival),
            last_used_at: Some(now),
            created_at: now,
            updated_at: now,
        },
        RecordedTransition {
            id: "reliable-step-2".to_owned(),
            user_uuid_id: None,
            package_name: pkg.to_owned(),
            from_screen_id: "cart".to_owned(),
            to_screen_id: "checkout".to_owned(),
            action_type: "tap".to_owned(),
            selector: json!({ "id": "proceed_checkout" }),
            is_dangerous: false,
            repeatable: true,
            is_relaunch: false,
            success_count: 95,
            failure_count: 5,
            unknown_count: 0,
            wrong_screen_count: 5,
            avg_duration_ms: 600,
            ewma_duration_ms: 600.0,
            recovery_ms_avg: 500.0,
            last_app_version: Some("1.0.0".to_owned()),
            last_android_version: Some("14".to_owned()),
            last_device_id: Some("bench-dev".to_owned()),
            last_outcome_kind: Some(ActionOutcomeKind::ConfirmedArrival),
            last_used_at: Some(now),
            created_at: now,
            updated_at: now,
        },
    ];

    vec![
        BenchmarkTaskSpec {
            name: "shortcut_vs_reliable_two_step_redmi".to_owned(),
            request: RoutePlanRequest {
                package_name: pkg.to_owned(),
                current_screen_id: "home".to_owned(),
                destination_screen_id: "checkout".to_owned(),
                app_version: Some("1.0.0".to_owned()),
                android_version: Some("14".to_owned()),
                device_id: Some("redmi-dev".to_owned()),
                allow_dangerous_actions: false,
                allow_relaunch: false,
                app_entry_screen_id: None,
                relaunch_startup_ms: None,
                max_alternatives: Some(2),
                candidate_limit: None,
                now: Some(now),
            },
            transitions: transitions.clone(),
            observations: Vec::new(),
            trials: 200,
            device_profile: Some("redmi".to_owned()),
        },
        BenchmarkTaskSpec {
            name: "shortcut_vs_reliable_two_step_emulator".to_owned(),
            request: RoutePlanRequest {
                package_name: pkg.to_owned(),
                current_screen_id: "home".to_owned(),
                destination_screen_id: "checkout".to_owned(),
                app_version: Some("1.0.0".to_owned()),
                android_version: Some("14".to_owned()),
                device_id: Some("emulator-5554".to_owned()),
                allow_dangerous_actions: false,
                allow_relaunch: false,
                app_entry_screen_id: None,
                relaunch_startup_ms: None,
                max_alternatives: Some(2),
                candidate_limit: None,
                now: Some(now),
            },
            transitions,
            observations: Vec::new(),
            trials: 200,
            device_profile: Some("emulator".to_owned()),
        },
    ]
}
