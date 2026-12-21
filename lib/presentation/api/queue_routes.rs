use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures_util::stream::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio_stream::wrappers::BroadcastStream;

use crate::core::logs::Redactor;
use crate::core::response::{ApiError, ApiResponse};
use crate::domain::models::queue::{
    AnswerDecisionRequest, AnswerDecisionResult, CancelRunRequest, CompleteExternalRun,
    CreateDecisionRequest, CreateExternalRun, CreateInputSetRequest, DeleteRunQuery, ExternalEvent,
    FeedbackSubmission, InputSet, ListDecisionsQuery, ListInputSetsQuery, ListRunsQuery,
    PauseNotice, PauseRunRequest, PendingDecision, QueueControlState, QueueStatusOverview,
    QueueStopRequest, ReprioritizeRequest, ResumeRunRequest, ResumeRunResult, Run, RunDetail,
    RunEvent, RunProgress, RunStep, SubmitFeedbackRequest, SubmitRunRequest, UpdateInputSetRequest,
    UpdateQueueSettingsRequest,
};
use crate::domain::services::queue::{QueueError, QueueService};
use crate::presentation::api::AppState;

fn queue_service(state: &AppState) -> QueueService {
    let redactor = Redactor::from_settings(state.system.settings());
    QueueService::with_redactor(state.system.db().clone(), redactor)
        .with_devices(state.devices.clone())
        .with_events(state.queue_events.clone())
}

pub(super) fn extract_user_uuid(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-uuid")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn map_err(err: QueueError) -> ApiError {
    match err {
        QueueError::BadRequest {
            code,
            message,
            details,
        } => {
            let mut api = ApiError::bad_request(code, message);
            if let Some(d) = details {
                api = api.with_details(d);
            }
            api
        }
        QueueError::Unprocessable {
            code,
            message,
            details,
        } => {
            let mut api = ApiError::unprocessable_entity(code, message);
            if let Some(d) = details {
                api = api.with_details(d);
            }
            api
        }
        QueueError::NotFound { code, message } => ApiError::not_found(code, message),
        QueueError::Conflict {
            code,
            message,
            details,
        } => {
            let mut api = ApiError::conflict(code, message);
            if let Some(d) = details {
                api = api.with_details(d);
            }
            api
        }
        QueueError::Database(message) => {
            ApiError::internal("database_error", format!("Database error: {message}"))
        }
    }
}

pub fn external_routes() -> Router<AppState> {
    Router::new()
        .route("/runs/external", post(create_external_run))
        .route("/runs/{id}/complete", post(complete_external_run))
        .route("/runs/{id}/events", post(external_event))
}

type Peer = Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/queue", get(queue_status_handler))
        .route("/queue/status", get(queue_status_handler))
        .route("/queue/stop", post(queue_stop_handler))
        .route("/queue/resume", post(queue_resume_handler))
        .route("/queue/settings", patch(queue_settings_handler))
        .route("/runs", post(submit_run_handler).get(list_runs_handler))
        .route("/runs/events/stream", get(run_events_stream_handler))
        .route(
            "/runs/{id}",
            get(get_run_handler).delete(delete_run_handler),
        )
        .route("/runs/{id}/progress", get(get_run_progress_handler))
        .route("/runs/{id}/steps", get(get_run_steps_handler))
        .route("/runs/{id}/events", get(get_run_events_handler))
        .route("/runs/{id}/pause", post(pause_run_handler))
        .route("/runs/{id}/sign-in", post(sign_in_pause_handler))
        .route("/runs/{id}/resume", post(resume_run_handler))
        .route("/runs/{id}/cancel", post(cancel_run_handler))
        .route("/runs/{id}/force-stop", post(force_stop_run_handler))
        .route("/runs/{id}/reprioritize", post(reprioritize_run_handler))
        .route("/runs/{id}/priority", patch(reprioritize_run_handler))
        .route("/runs/{id}/decisions", post(create_decision_handler))
        .route(
            "/runs/{id}/decisions/{decision_id}/answer",
            post(answer_decision_handler),
        )
        .route("/decisions", get(list_decisions_handler))
        .route("/decisions/{decision_id}", get(get_decision_handler))
        .route(
            "/input-sets",
            post(create_input_set_handler).get(list_input_sets_handler),
        )
        .route(
            "/input-sets/{id}",
            get(get_input_set_handler)
                .put(update_input_set_handler)
                .patch(update_input_set_handler)
                .delete(delete_input_set_handler),
        )
        .route(
            "/feedback",
            post(submit_feedback_handler).get(list_feedback_handler),
        )
}

// -----------------------------------------------------------------------------
// Queue control handlers
// -----------------------------------------------------------------------------

async fn queue_status_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<QueueStatusOverview>, ApiError> {
    let data = queue_service(&state)
        .get_queue_status()
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "queue_status_retrieved",
        "Queue status retrieved.",
        data,
    ))
}

async fn queue_stop_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<QueueStopRequest>>,
) -> Result<ApiResponse<QueueControlState>, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let user_uuid = extract_user_uuid(&headers);
    let data = queue_service(&state)
        .stop_queue(req.reason, user_uuid)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "queue_stopped",
        "Queue-wide stop activated. Dispatching and timeout recovery are paused.",
        data,
    ))
}

async fn queue_resume_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<QueueControlState>, ApiError> {
    let data = queue_service(&state)
        .resume_queue()
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "queue_resumed",
        "Queue-wide stop cleared. Dispatching is enabled.",
        data,
    ))
}

async fn queue_settings_handler(
    State(state): State<AppState>,
    Json(req): Json<UpdateQueueSettingsRequest>,
) -> Result<ApiResponse<QueueControlState>, ApiError> {
    let data = queue_service(&state)
        .update_queue_settings(req.default_decision_wait_seconds)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "queue_settings_updated",
        "Queue settings updated.",
        data,
    ))
}

// -----------------------------------------------------------------------------
// Run handlers
// -----------------------------------------------------------------------------

async fn submit_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SubmitRunRequest>,
) -> Result<ApiResponse<Run>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let data = queue_service(&state)
        .submit_run(req, user_uuid)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::created(
        "run_submitted",
        "Run submitted to persistent queue.",
        data,
    ))
}

async fn list_runs_handler(
    headers: HeaderMap,
    peer: Peer,
    State(state): State<AppState>,
    Query(query): Query<ListRunsQuery>,
) -> Result<ApiResponse<Vec<Run>>, ApiError> {
    let queue = queue_service(&state);
    let data =
        if super::authorize_local_engine(&state, &headers, peer.as_ref().map(|p| &p.0), true)
            .is_ok()
        {
            queue
                .list_runs_for(query, extract_user_uuid(&headers).as_deref())
                .await
        } else {
            queue.list_runs(query).await
        }
        .map_err(map_err)?;
    Ok(ApiResponse::ok("runs_retrieved", "Runs retrieved.", data))
}

async fn get_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    Path(id): Path<String>,
) -> Result<ApiResponse<RunDetail>, ApiError> {
    let data = readable_queue(&state, &headers, peer, &id)
        .await?
        .get_run_detail(&id)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok("run_retrieved", "Run retrieved.", data))
}

async fn delete_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<DeleteRunQuery>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let force = query.force.unwrap_or(false);
    mutable_queue(&state, &headers, &id)
        .await?
        .delete_run(&id, force)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_deleted",
        "Run deleted.",
        serde_json::json!({ "id": id, "deleted": true }),
    ))
}

async fn get_run_progress_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    Path(id): Path<String>,
) -> Result<ApiResponse<RunProgress>, ApiError> {
    let data = readable_queue(&state, &headers, peer, &id)
        .await?
        .get_run_progress(&id)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_progress_retrieved",
        "Run progress retrieved.",
        data,
    ))
}

async fn get_run_steps_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    Path(id): Path<String>,
) -> Result<ApiResponse<Vec<RunStep>>, ApiError> {
    let data = readable_queue(&state, &headers, peer, &id)
        .await?
        .get_run_steps(&id)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_steps_retrieved",
        "Run steps retrieved.",
        data,
    ))
}

async fn get_run_events_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    Path(id): Path<String>,
) -> Result<ApiResponse<Vec<RunEvent>>, ApiError> {
    let data = readable_queue(&state, &headers, peer, &id)
        .await?
        .get_run_events(&id)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_events_retrieved",
        "Run events retrieved.",
        data,
    ))
}

async fn pause_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<PauseRunRequest>>,
) -> Result<ApiResponse<Run>, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let data = mutable_queue(&state, &headers, &id)
        .await?
        .request_pause(&id, req)
        .await
        .map_err(map_err)?;
    let text = if data.pause_requested {
        "Pause requested; run will pause at the next action boundary."
    } else {
        "Run paused and device released."
    };
    Ok(ApiResponse::ok("run_pause_updated", text, data))
}

async fn resume_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<ResumeRunRequest>>,
) -> Result<ApiResponse<ResumeRunResult>, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let data = mutable_queue(&state, &headers, &id)
        .await?
        .resume_run(&id, req)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_resumed",
        "Run resumed and re-queued.",
        data,
    ))
}

async fn cancel_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<CancelRunRequest>>,
) -> Result<ApiResponse<Run>, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let data = mutable_queue(&state, &headers, &id)
        .await?
        .cancel_run(&id, req.reason)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_cancelled",
        "Run cancelled and device released.",
        data,
    ))
}

async fn force_stop_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<CancelRunRequest>>,
) -> Result<ApiResponse<Run>, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let data = mutable_queue(&state, &headers, &id)
        .await?
        .force_stop_run(&id, req.reason)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_force_stopped",
        "Run force-stopped and device released.",
        data,
    ))
}

async fn reprioritize_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ReprioritizeRequest>,
) -> Result<ApiResponse<Run>, ApiError> {
    let data = mutable_queue(&state, &headers, &id)
        .await?
        .reprioritize_run(&id, req.priority)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "run_reprioritized",
        "Run priority updated without preempting active runs.",
        data,
    ))
}

// -----------------------------------------------------------------------------
// Decision handlers
// -----------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct SignInPauseRequest {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    observed_screen: Option<Value>,
}

#[derive(serde::Serialize)]
struct SignInPauseData {
    run: Run,
    pause_notice: PauseNotice,
}

async fn sign_in_pause_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<SignInPauseRequest>>,
) -> Result<ApiResponse<SignInPauseData>, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let reason = req
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("sign_in_required");
    let (run, pause_notice) = mutable_queue(&state, &headers, &id)
        .await?
        .pause_for_sign_in(&id, reason, req.observed_screen.as_ref())
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "sign_in_pause_created",
        "Run paused for human sign-in takeover.",
        SignInPauseData { run, pause_notice },
    ))
}

async fn run_events_stream_handler(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let receiver = state.queue_events.subscribe();
    let stream = BroadcastStream::new(receiver).filter_map(|item| async move {
        match item {
            Ok(val) => {
                let event_name = val
                    .get("event_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("run_event")
                    .to_owned();
                let data = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_owned());
                Some(Ok::<Event, Infallible>(
                    Event::default().event(event_name).data(data),
                ))
            }
            Err(_) => None,
        }
    });

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

#[derive(serde::Serialize)]
struct CreatedDecisionData {
    run: Run,
    decision: PendingDecision,
    pause_notice: PauseNotice,
}

async fn create_decision_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<CreateDecisionRequest>,
) -> Result<ApiResponse<CreatedDecisionData>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let (run, decision, pause_notice) = mutable_queue(&state, &headers, &id)
        .await?
        .pause_for_decision(&id, req, user_uuid)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::created(
        "decision_pause_created",
        "Run paused for caller decision.",
        CreatedDecisionData {
            run,
            decision,
            pause_notice,
        },
    ))
}

async fn list_decisions_handler(
    State(state): State<AppState>,
    Query(query): Query<ListDecisionsQuery>,
) -> Result<ApiResponse<Vec<PendingDecision>>, ApiError> {
    let data = queue_service(&state)
        .list_decisions(query)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "decisions_retrieved",
        "Pending decisions retrieved.",
        data,
    ))
}

async fn get_decision_handler(
    State(state): State<AppState>,
    Path(decision_id): Path<String>,
) -> Result<ApiResponse<PendingDecision>, ApiError> {
    let data = queue_service(&state)
        .get_decision(&decision_id)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "decision_retrieved",
        "Decision retrieved.",
        data,
    ))
}

async fn answer_decision_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((run_id, decision_id)): Path<(String, String)>,
    Json(req): Json<AnswerDecisionRequest>,
) -> Result<ApiResponse<AnswerDecisionResult>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let data = mutable_queue(&state, &headers, &run_id)
        .await?
        .answer_decision(&run_id, &decision_id, req, user_uuid)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "decision_answered",
        "Decision answered without modifying saved flows.",
        data,
    ))
}

// -----------------------------------------------------------------------------
// Input set handlers
// -----------------------------------------------------------------------------

async fn create_input_set_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateInputSetRequest>,
) -> Result<ApiResponse<InputSet>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let data = queue_service(&state)
        .create_input_set(req, user_uuid)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::created(
        "input_set_created",
        "Input set created.",
        data,
    ))
}

async fn list_input_sets_handler(
    State(state): State<AppState>,
    Query(query): Query<ListInputSetsQuery>,
) -> Result<ApiResponse<Vec<InputSet>>, ApiError> {
    let data = queue_service(&state)
        .list_input_sets(query)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "input_sets_retrieved",
        "Input sets retrieved.",
        data,
    ))
}

async fn get_input_set_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<ApiResponse<InputSet>, ApiError> {
    let data = queue_service(&state)
        .get_input_set(&id)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "input_set_retrieved",
        "Input set retrieved.",
        data,
    ))
}

async fn update_input_set_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateInputSetRequest>,
) -> Result<ApiResponse<InputSet>, ApiError> {
    let data = queue_service(&state)
        .update_input_set(&id, req)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "input_set_updated",
        "Input set updated.",
        data,
    ))
}

async fn delete_input_set_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    queue_service(&state)
        .delete_input_set(&id)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "input_set_deleted",
        "Input set deleted.",
        serde_json::json!({ "id": id, "deleted": true }),
    ))
}

// -----------------------------------------------------------------------------
// Feedback handlers
// -----------------------------------------------------------------------------

async fn submit_feedback_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SubmitFeedbackRequest>,
) -> Result<ApiResponse<FeedbackSubmission>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let data = queue_service(&state)
        .submit_feedback(req, user_uuid)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::created(
        "feedback_submitted",
        "Feedback submitted with private values redacted.",
        data,
    ))
}

async fn list_feedback_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<Vec<FeedbackSubmission>>, ApiError> {
    let data = queue_service(&state)
        .list_feedback()
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "feedback_retrieved",
        "Feedback submissions retrieved.",
        data,
    ))
}

async fn readable_queue(
    state: &AppState,
    headers: &HeaderMap,
    peer: Peer,
    id: &str,
) -> Result<QueueService, ApiError> {
    let queue = queue_service(state);
    let run = queue.get_run(id).await.map_err(map_err)?;
    if run.is_external {
        super::authorize_local_engine(state, headers, peer.as_ref().map(|p| &p.0), true)?;
        if run.user_uuid_id != extract_user_uuid(headers) {
            return Err(ApiError::not_found("run_not_found", "Run not found."));
        }
    }
    Ok(queue)
}

async fn mutable_queue(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<QueueService, ApiError> {
    let queue = queue_service(state);
    queue
        .authorize_run(id, extract_user_uuid(headers).as_deref(), true)
        .await
        .map_err(map_err)?;
    Ok(queue)
}

#[derive(serde::Serialize)]
struct CreatedExternalRun {
    run_id: String,
    #[serde(flatten)]
    run: Run,
}

async fn create_external_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateExternalRun>,
) -> Result<ApiResponse<CreatedExternalRun>, ApiError> {
    let run = queue_service(&state)
        .create_external_run(extract_user_uuid(&headers).as_deref(), req)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::created(
        "external_run_created",
        "External run started.",
        CreatedExternalRun {
            run_id: run.id.clone(),
            run,
        },
    ))
}

async fn external_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ExternalEvent>,
) -> Result<ApiResponse<RunEvent>, ApiError> {
    let event = queue_service(&state)
        .external_event(&id, extract_user_uuid(&headers).as_deref(), req)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "external_event_recorded",
        "External event recorded.",
        event,
    ))
}

async fn complete_external_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<CompleteExternalRun>,
) -> Result<ApiResponse<Run>, ApiError> {
    let run = queue_service(&state)
        .complete_external_run(&id, extract_user_uuid(&headers).as_deref(), req)
        .await
        .map_err(map_err)?;
    Ok(ApiResponse::ok(
        "external_run_finished",
        "External run closed.",
        run,
    ))
}
