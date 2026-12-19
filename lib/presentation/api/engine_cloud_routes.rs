use std::sync::LazyLock;

use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};

use crate::core::response::{ApiError, ApiResponse};
use crate::core::utils::extract_user_uuid;
use crate::dal::remote::CloudClient;
use crate::domain::models::{
    LocalCloudDisconnectRequest, LocalCloudEnrollRequest, LocalCloudStatusView,
};
use crate::domain::services::LocalCloudService;
use crate::presentation::api::AppState;
use crate::presentation::api::cloud_routes::{CloudJson, OptionalCloudJson};

static SHARED_CLOUD_CLIENT: LazyLock<Result<CloudClient, String>> =
    LazyLock::new(|| CloudClient::new().map_err(|err| err.to_string()));

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/cloud/status", get(cloud_status_handler))
        .route("/cloud/enroll", post(cloud_enroll_handler))
        .route("/cloud/disconnect", post(cloud_disconnect_handler))
}

fn shared_client() -> Result<&'static CloudClient, ApiError> {
    SHARED_CLOUD_CLIENT
        .as_ref()
        .map_err(|err| ApiError::internal("cloud_client_init_failed", err.clone()))
}

fn local_cloud_service(state: &AppState) -> LocalCloudService {
    LocalCloudService::new(state.system.db().clone())
}

async fn cloud_status_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<LocalCloudStatusView>, ApiError> {
    let data = local_cloud_service(&state).status().await?;
    Ok(ApiResponse::ok(
        "cloud_status_retrieved",
        "Local cloud enrollment status retrieved.",
        data,
    ))
}

async fn cloud_enroll_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    CloudJson(req): CloudJson<LocalCloudEnrollRequest>,
) -> Result<ApiResponse<LocalCloudStatusView>, ApiError> {
    let client = shared_client()?;
    let caller_uuid = extract_user_uuid(&headers);
    let data = local_cloud_service(&state)
        .enroll(client, req, caller_uuid.as_deref())
        .await?;
    Ok(ApiResponse::ok(
        "cloud_enrolled",
        "Local engine enrolled for Asodya cloud management.",
        data,
    ))
}

async fn cloud_disconnect_handler(
    State(state): State<AppState>,
    OptionalCloudJson(req): OptionalCloudJson<LocalCloudDisconnectRequest>,
) -> Result<ApiResponse<LocalCloudStatusView>, ApiError> {
    let client = shared_client()?;
    let data = local_cloud_service(&state)
        .disconnect(client, req.unwrap_or_default())
        .await?;
    Ok(ApiResponse::ok(
        "cloud_disconnected",
        "Local engine disconnected from Asodya cloud; standalone operations continue.",
        data,
    ))
}
