use super::{AppState, queue_routes::extract_user_uuid};
use crate::core::{
    logs::Redactor,
    response::{ApiError, ApiResponse},
};
use crate::domain::services::telemetry::{Filters, Telemetry};
use axum::{
    Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{StreamExt, stream};
use serde_json::Value;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/telemetry/actions", get(actions))
        .route("/telemetry/summary", get(summary))
        .route("/telemetry/export.ndjson", get(export))
}
fn filters(
    query: Result<Query<Filters>, axum::extract::rejection::QueryRejection>,
) -> Result<Filters, ApiError> {
    query.map(|Query(f)| f).map_err(|_| ApiError::bad_request("invalid_telemetry_filter","Invalid filter name or value. Use RFC 3339 timestamps, boolean success and unsigned pagination values."))
}
fn service(state: &AppState, filters: &Filters) -> Result<Telemetry, ApiError> {
    filters
        .validate()
        .map_err(|e| ApiError::bad_request("invalid_telemetry_filter", e))?;
    Ok(Telemetry::new(
        state.system.db().clone(),
        Redactor::from_settings(state.system.settings()),
    ))
}
fn storage_error(error: sqlx::Error) -> ApiError {
    tracing::error!(error_kind=?std::mem::discriminant(&error),"Telemetry query failed");
    ApiError::internal(
        "telemetry_query_failed",
        "Unable to read execution telemetry.",
    )
}
async fn actions(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<Filters>, axum::extract::rejection::QueryRejection>,
) -> Result<ApiResponse<Value>, ApiError> {
    let f = filters(query)?;
    let data = service(&st, &f)?
        .actions(&f, extract_user_uuid(&headers).as_deref())
        .await
        .map_err(storage_error)?;
    Ok(ApiResponse::ok(
        "telemetry_actions",
        "Action history retrieved.",
        data,
    ))
}
async fn summary(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<Filters>, axum::extract::rejection::QueryRejection>,
) -> Result<ApiResponse<Value>, ApiError> {
    let f = filters(query)?;
    if f.limit.is_some() || f.offset.is_some() {
        return Err(ApiError::bad_request(
            "invalid_telemetry_filter",
            "Pagination is available only for action lists.",
        ));
    }
    let data = service(&st, &f)?
        .summary(&f, extract_user_uuid(&headers).as_deref())
        .await
        .map_err(storage_error)?;
    Ok(ApiResponse::ok(
        "telemetry_summary",
        "Action metrics retrieved.",
        data,
    ))
}
async fn export(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<Filters>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let f = filters(query)?;
    if f.limit.is_some()
        || f.offset.is_some()
        || f.action_type.is_some()
        || f.device_id.is_some()
        || f.success.is_some()
        || f.package_name.is_some()
    {
        return Err(ApiError::bad_request(
            "invalid_telemetry_filter",
            "Export supports since, until, flow_id, run_id and platform.",
        ));
    }
    let mut records = service(&st, &f)?.export(&f, extract_user_uuid(&headers).as_deref());
    let first = records.next().await.transpose().map_err(storage_error)?;
    let body =
        Body::from_stream(stream::iter(first.into_iter().map(Ok::<_, sqlx::Error>)).chain(records));
    Ok(([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response())
}
