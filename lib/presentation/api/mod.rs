pub mod cloud_routes;
pub mod device_routes;
pub mod engine_cloud_routes;
pub mod engine_routes;
pub mod flow_routes;
pub mod queue_routes;
pub mod schemas;
pub mod telemetry_routes;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::get;
use futures_util::stream::{self, Stream, StreamExt};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;

use crate::core::logs::LogHub;
use crate::core::response::{ApiError, ApiResponse};
use crate::core::settings::ServiceKind;
use crate::dal::local::adb::CommandAdbClient;
use crate::dal::local::emulator::LocalEmulatorManager;
use crate::dal::local::ios::ExperimentalIosStub;
use crate::domain::services::devices::DeviceService;
use crate::domain::{SystemService, TaskRegistry};
use crate::presentation::api::schemas::{HealthData, LogsStreamQuery, ReadyData, VersionData};

const DEFAULT_LOGS_REPLAY_LIMIT: usize = 50;
const MAX_LOGS_REPLAY_LIMIT: usize = 256;
const DEFAULT_QUEUE_EVENTS_CAPACITY: usize = 256;

#[derive(Clone)]
pub struct AppState {
    pub system: SystemService,
    pub logs: LogHub,
    pub tasks: TaskRegistry,
    pub devices: DeviceService,
    pub queue_events: broadcast::Sender<Value>,
}

impl AppState {
    pub fn new(system: SystemService, logs: LogHub) -> Self {
        let tasks = TaskRegistry::new(system.settings().service);
        let devices = match system.settings().adb_path.as_deref() {
            Some(adb_path) => DeviceService::with_adapters(
                system.db().clone(),
                Arc::new(CommandAdbClient::new(adb_path)),
                Arc::new(LocalEmulatorManager::from_env()),
                Arc::new(ExperimentalIosStub::new()),
            ),
            None => DeviceService::new(system.db().clone()),
        };
        let devices = if system.settings().browser.enabled {
            devices.with_browser(crate::domain::services::devices::browser_adapter(
                system.settings().browser.clone(),
            ))
        } else {
            devices
        };
        let (queue_events, _) = broadcast::channel(DEFAULT_QUEUE_EVENTS_CAPACITY);
        Self {
            system,
            logs,
            tasks,
            devices,
            queue_events,
        }
    }

    pub fn with_devices(mut self, devices: DeviceService) -> Self {
        self.devices = devices;
        self
    }
}

pub fn build_router(state: AppState) -> Router {
    match state.system.settings().service {
        ServiceKind::Engine => engine_routes::router(state),
        ServiceKind::Cloud => cloud_routes::router(state),
    }
}

pub(crate) fn base_public_routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(health_handler))
        .route("/ready", get(ready_handler))
        .route("/version", get(version_handler))
}

pub(crate) fn base_routes() -> Router<AppState> {
    base_public_routes().route("/logs/stream", get(logs_stream_handler))
}

pub async fn local_engine_guard(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>();
    authorize_local_engine(&state, req.headers(), peer, false)?;
    Ok(next.run(req).await)
}

// External telemetry never trusts an owner header without an authenticated
// transport, including in Android-only mode and when peer data is missing.
pub(crate) async fn external_engine_guard(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>();
    authorize_local_engine(&state, req.headers(), peer, true)?;
    Ok(next.run(req).await)
}

pub(crate) fn authorize_local_engine(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    peer: Option<&ConnectInfo<SocketAddr>>,
    external: bool,
) -> Result<(), ApiError> {
    if state.system.settings().service != ServiceKind::Engine {
        return Ok(());
    }
    let connect_ip = peer.map(|info| info.0.ip());
    let local_token = state.system.settings().local_token();

    // A page in the managed browser runs on this host too. Loopback alone
    // authorizes native callers, never a request originating in web content.
    let strict = external || state.system.settings().browser.enabled;
    let from_browser =
        strict && (headers.contains_key("origin") || headers.contains_key("sec-fetch-mode"));
    if let Some(ip) = connect_ip
        && ip.is_loopback()
        && !from_browser
    {
        return Ok(());
    }

    if let Some(expected_token) = local_token {
        let presented = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| {
                let (scheme, token) = raw.split_once(' ')?;
                if scheme.eq_ignore_ascii_case("bearer") {
                    Some(token.trim())
                } else {
                    None
                }
            })
            .unwrap_or("");
        if constant_time_str_eq(presented, expected_token) {
            return Ok(());
        }
        return Err(ApiError::unauthorized(
            "local_auth_required",
            "Loopback connection or valid AUTODROID_LOCAL_TOKEN bearer authorization is required.",
        ));
    }

    if connect_ip.is_some() || strict {
        return Err(ApiError::forbidden(
            "local_access_forbidden",
            "This endpoint is restricted to loopback access on the local engine host.",
        ));
    }

    Ok(())
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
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

pub async fn health_handler(State(state): State<AppState>) -> ApiResponse<HealthData> {
    let label = state.system.settings().service.display_label();
    let data = state.system.health();
    ApiResponse::ok("health_ok", format!("{label} is healthy."), data)
}

pub async fn ready_handler(
    State(state): State<AppState>,
) -> Result<ApiResponse<ReadyData>, ApiError> {
    let label = state.system.settings().service.display_label();
    match state.system.readiness().await {
        Ok(data) => Ok(ApiResponse::ok(
            "service_ready",
            format!("{label} is ready."),
            data,
        )),
        Err(failure) => Err(ApiError::service_unavailable(
            "service_not_ready",
            format!("{label} storage is not ready."),
        )
        .with_details(failure.details)),
    }
}

pub async fn version_handler(State(state): State<AppState>) -> ApiResponse<VersionData> {
    let label = state.system.settings().service.display_label();
    let data = state.system.version();
    ApiResponse::ok(
        "version_retrieved",
        format!("{label} version retrieved."),
        data,
    )
}

pub async fn logs_stream_handler(
    State(state): State<AppState>,
    Query(query): Query<LogsStreamQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let limit = query
        .limit
        .unwrap_or(DEFAULT_LOGS_REPLAY_LIMIT)
        .min(MAX_LOGS_REPLAY_LIMIT);
    let receiver = state.logs.subscribe();
    let recent = state.logs.recent(limit);

    let replay_stream = stream::iter(
        recent
            .into_iter()
            .map(|line| Ok::<Event, Infallible>(Event::default().data(line))),
    );
    let live_stream = BroadcastStream::new(receiver).filter_map(|item| async move {
        match item {
            Ok(line) => Some(Ok::<Event, Infallible>(Event::default().data(line))),
            Err(_) => None,
        }
    });

    Sse::new(replay_stream.chain(live_stream)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

pub async fn fallback_not_found() -> ApiError {
    ApiError::not_found("route_not_found", "The requested endpoint was not found.")
}
