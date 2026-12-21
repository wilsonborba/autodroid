use axum::Extension;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::net::SocketAddr;

use crate::core::response::{ApiError, ApiResponse};
use crate::dal::local::adb::{AdbConnectResult, WifiConnectRequest, WifiPairRequest};
use crate::dal::local::emulator::{EmulatorStartResult, EmulatorStopResult, HostCapacity};
use crate::dal::local::ios::IosAdapterStatus;
use crate::domain::models::device::{
    AllocationPolicy, BrowserActionRequest, ConfirmIdentityRequest, CreateDeviceGroupRequest,
    Device, DeviceActionRequest, DeviceAssociations, DeviceGroup, DeviceGroupDetail,
    DiscoverDevicesResult, EmulatorListResult, PairWifiResponse, RegisterBrowserRequest,
    UpdateAllocationPolicyRequest, UpdateDeviceGroupRequest, UpdateDeviceRequest,
};
use crate::domain::services::devices::DeviceServiceError;
use crate::presentation::api::AppState;

pub fn browser_routes() -> Router<AppState> {
    Router::new()
        .route("/devices/browser-profiles", post(register_browser))
        .route("/devices/{device_id}/browser-actions", post(browser_action))
        .route("/devices/{device_id}/stop-browser", post(stop_browser))
}

async fn register_browser(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RegisterBrowserRequest>,
) -> Result<ApiResponse<Device>, ApiError> {
    let target = state
        .devices
        .register_browser(&req.display_name, extract_user_uuid(&headers))
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::created(
        "browser_profile_created",
        "Browser profile registered.",
        target,
    ))
}

async fn browser_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<BrowserActionRequest>,
) -> Result<ApiResponse<Value>, ApiError> {
    let direct = state
        .devices
        .execute_browser_action(&id, &req, extract_user_uuid(&headers))
        .await
        .map_err(map_error)?;
    let result = direct.result;
    let gate = &result.screen.metadata["gate"];
    let (code, message) = match gate.as_str() {
        Some("waiting_for_sign_in") => (
            "waiting_for_sign_in",
            "Complete verification in the browser.",
        ),
        Some("waiting_for_decision") => (
            "waiting_for_decision",
            "A choice is required in the browser.",
        ),
        _ => ("browser_action_executed", "Browser action completed."),
    };
    let mut data = json!({"gate":gate,"screen":result.screen,"png_base64":result.png_base64});
    if let Some(step) = direct.step_id {
        data["run_id"] = json!(req.run_id);
        data["step_id"] = json!(step);
        data["observation_id"] = json!(direct.observation_id);
    }
    Ok(ApiResponse::ok(code, message, data))
}

async fn stop_browser(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<ApiResponse<Value>, ApiError> {
    state
        .devices
        .browser_for(&id)
        .await
        .map_err(map_error)?
        .stop(&id)
        .await
        .map_err(|e| map_error(DeviceServiceError::External(e.to_string())))?;
    Ok(ApiResponse::ok(
        "browser_stopped",
        "Browser closed. The profile was retained.",
        json!({"device_id":id}),
    ))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/devices", get(list_devices_handler))
        .route("/devices/discover", post(discover_devices_handler))
        .route("/devices/pair-wifi", post(pair_wifi_handler))
        .route("/devices/connect-wifi", post(connect_wifi_handler))
        .route(
            "/devices/{device_id}",
            get(get_device_handler).patch(update_device_handler),
        )
        .route(
            "/devices/{device_id}/confirm-identity",
            post(confirm_identity_handler),
        )
        .route("/devices/{device_id}/actions", post(device_action_handler))
        .route(
            "/devices/{device_id}/associations",
            get(device_associations_handler),
        )
        .route(
            "/allocation-policy",
            get(get_allocation_policy_handler).put(update_allocation_policy_handler),
        )
        .route(
            "/device-groups",
            get(list_device_groups_handler).post(create_device_group_handler),
        )
        .route(
            "/device-groups/{group_id}",
            get(get_device_group_handler)
                .patch(update_device_group_handler)
                .delete(delete_device_group_handler),
        )
        .route(
            "/device-groups/{group_id}/members/{device_id}",
            post(add_group_member_handler).delete(remove_group_member_handler),
        )
        .route("/emulators", get(list_emulators_handler))
        .route("/emulators/{avd}/start", post(start_emulator_handler))
        .route("/emulators/{avd}/stop", post(stop_emulator_handler))
        .route("/host/capacity", get(host_capacity_handler))
        .route("/ios/status", get(ios_status_handler))
}

fn extract_user_uuid(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-uuid")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn map_error(err: DeviceServiceError) -> ApiError {
    match err {
        DeviceServiceError::NotFound(text) => ApiError::not_found("resource_not_found", text),
        DeviceServiceError::Conflict(text) => ApiError::conflict("resource_conflict", text),
        DeviceServiceError::BadRequest(text) => ApiError::bad_request("invalid_request", text),
        DeviceServiceError::External(text) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "adapter_error", text)
        }
        DeviceServiceError::Database(text) => ApiError::internal("database_error", text),
    }
}

async fn list_devices_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<Vec<Device>>, ApiError> {
    let devices = state.devices.list_devices().await.map_err(map_error)?;
    Ok(ApiResponse::ok(
        "devices_listed",
        "Devices retrieved.",
        devices,
    ))
}

async fn discover_devices_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<ApiResponse<DiscoverDevicesResult>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let result = state
        .devices
        .discover_devices(user_uuid)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "devices_discovered",
        "Device discovery completed.",
        result,
    ))
}

async fn pair_wifi_handler(
    State(state): State<AppState>,
    Json(req): Json<WifiPairRequest>,
) -> Result<ApiResponse<PairWifiResponse>, ApiError> {
    let result = state.devices.pair_wifi(&req).await.map_err(map_error)?;
    if !result.pair.success {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "wifi_pair_failed",
            result.pair.message,
        ));
    }
    Ok(ApiResponse::ok(
        "wifi_device_paired",
        "Wi-Fi pairing completed.",
        result,
    ))
}

async fn connect_wifi_handler(
    State(state): State<AppState>,
    Json(req): Json<WifiConnectRequest>,
) -> Result<ApiResponse<AdbConnectResult>, ApiError> {
    let result = state.devices.connect_wifi(&req).await.map_err(map_error)?;
    if !result.success {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "wifi_connect_failed",
            result.message,
        ));
    }
    Ok(ApiResponse::ok(
        "wifi_device_connected",
        "Wi-Fi device connected.",
        result,
    ))
}

async fn get_device_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Result<ApiResponse<Device>, ApiError> {
    let device = state
        .devices
        .get_device(&device_id)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_retrieved",
        "Device retrieved.",
        device,
    ))
}

async fn update_device_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(req): Json<UpdateDeviceRequest>,
) -> Result<ApiResponse<Device>, ApiError> {
    let device = state
        .devices
        .update_device(&device_id, &req)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok("device_updated", "Device updated.", device))
}

async fn confirm_identity_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(req): Json<ConfirmIdentityRequest>,
) -> Result<ApiResponse<Device>, ApiError> {
    let device = state
        .devices
        .confirm_identity(&device_id, &req)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_identity_confirmed",
        "Device identity confirmation applied.",
        device,
    ))
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum DirectAction {
    Android(Box<DeviceActionRequest>),
    Browser(BrowserActionRequest),
}

async fn device_action_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(device_id): Path<String>,
    Json(action): Json<DirectAction>,
) -> Result<Response, ApiError> {
    let req = match action {
        DirectAction::Browser(req) => {
            if !state.system.settings().browser.enabled {
                return Err(ApiError::not_found(
                    "resource_not_found",
                    "Browser support is disabled.",
                ));
            }
            return browser_action(State(state), headers, Path(device_id), Json(req))
                .await
                .map(IntoResponse::into_response);
        }
        DirectAction::Android(req) => req,
    };
    if req.run_id.is_some() && !state.system.settings().browser.enabled {
        super::authorize_local_engine(&state, &headers, peer.as_ref().map(|ext| &ext.0), true)?;
    }
    let user_uuid = extract_user_uuid(&headers);
    let result = state
        .devices
        .execute_device_action_with_user(&device_id, &req, user_uuid)
        .await
        .map_err(map_error)?;
    Ok(
        ApiResponse::ok("device_action_executed", "Device action executed.", result)
            .into_response(),
    )
}

async fn device_associations_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Result<ApiResponse<DeviceAssociations>, ApiError> {
    let associations = state
        .devices
        .device_associations(&device_id)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_associations_retrieved",
        "Device associations retrieved.",
        associations,
    ))
}

async fn get_allocation_policy_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<AllocationPolicy>, ApiError> {
    let policy = state
        .devices
        .get_allocation_policy()
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "allocation_policy_retrieved",
        "Allocation policy retrieved.",
        policy,
    ))
}

async fn update_allocation_policy_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<UpdateAllocationPolicyRequest>,
) -> Result<ApiResponse<AllocationPolicy>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let policy = state
        .devices
        .update_allocation_policy(&req, user_uuid)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "allocation_policy_updated",
        "Allocation policy updated.",
        policy,
    ))
}

async fn list_device_groups_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<Vec<DeviceGroup>>, ApiError> {
    let groups = state
        .devices
        .list_device_groups()
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_groups_listed",
        "Device groups retrieved.",
        groups,
    ))
}

async fn create_device_group_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateDeviceGroupRequest>,
) -> Result<ApiResponse<DeviceGroup>, ApiError> {
    let user_uuid = extract_user_uuid(&headers);
    let group = state
        .devices
        .create_device_group(&req, user_uuid)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::created(
        "device_group_created",
        "Device group created.",
        group,
    ))
}

async fn get_device_group_handler(
    State(state): State<AppState>,
    Path(group_id): Path<String>,
) -> Result<ApiResponse<DeviceGroupDetail>, ApiError> {
    let detail = state
        .devices
        .get_device_group_detail(&group_id)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_group_retrieved",
        "Device group retrieved.",
        detail,
    ))
}

async fn update_device_group_handler(
    State(state): State<AppState>,
    Path(group_id): Path<String>,
    Json(req): Json<UpdateDeviceGroupRequest>,
) -> Result<ApiResponse<DeviceGroup>, ApiError> {
    let group = state
        .devices
        .update_device_group(&group_id, &req)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_group_updated",
        "Device group updated.",
        group,
    ))
}

async fn delete_device_group_handler(
    State(state): State<AppState>,
    Path(group_id): Path<String>,
) -> Result<ApiResponse<Value>, ApiError> {
    state
        .devices
        .delete_device_group(&group_id)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_group_deleted",
        "Device group deleted.",
        json!({
            "group_id": group_id,
            "deleted": true,
        }),
    ))
}

async fn add_group_member_handler(
    State(state): State<AppState>,
    Path((group_id, device_id)): Path<(String, String)>,
) -> Result<ApiResponse<DeviceGroup>, ApiError> {
    let group = state
        .devices
        .add_group_member(&group_id, &device_id)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_group_member_added",
        "Device added to group.",
        group,
    ))
}

async fn remove_group_member_handler(
    State(state): State<AppState>,
    Path((group_id, device_id)): Path<(String, String)>,
) -> Result<ApiResponse<DeviceGroup>, ApiError> {
    let group = state
        .devices
        .remove_group_member(&group_id, &device_id)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "device_group_member_removed",
        "Device removed from group.",
        group,
    ))
}

async fn list_emulators_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<EmulatorListResult>, ApiError> {
    let result = state.devices.list_emulators().await.map_err(map_error)?;
    Ok(ApiResponse::ok(
        "emulators_listed",
        "Emulators and host capacity retrieved.",
        result,
    ))
}

async fn start_emulator_handler(
    State(state): State<AppState>,
    Path(avd): Path<String>,
) -> Result<ApiResponse<EmulatorStartResult>, ApiError> {
    let result = state
        .devices
        .start_emulator(&avd)
        .await
        .map_err(map_error)?;
    Ok(ApiResponse::ok(
        "emulator_started",
        "Emulator start requested.",
        result,
    ))
}

async fn stop_emulator_handler(
    State(state): State<AppState>,
    Path(avd): Path<String>,
) -> Result<ApiResponse<EmulatorStopResult>, ApiError> {
    let result = state.devices.stop_emulator(&avd).await.map_err(map_error)?;
    Ok(ApiResponse::ok(
        "emulator_stopped",
        "Emulator stop requested.",
        result,
    ))
}

async fn host_capacity_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<HostCapacity>, ApiError> {
    let capacity = state.devices.host_capacity().await.map_err(map_error)?;
    Ok(ApiResponse::ok(
        "host_capacity_retrieved",
        "Host capacity retrieved.",
        capacity,
    ))
}

async fn ios_status_handler(State(state): State<AppState>) -> ApiResponse<IosAdapterStatus> {
    let status = state.devices.ios_status().await;
    ApiResponse::ok(
        "ios_status_retrieved",
        "Experimental iOS adapter status retrieved.",
        status,
    )
}
