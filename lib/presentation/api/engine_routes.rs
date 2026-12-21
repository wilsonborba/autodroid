use axum::Router;
use axum::middleware;
use axum::routing::get;

use crate::presentation::api::{
    AppState, base_public_routes, device_routes, engine_cloud_routes, fallback_not_found,
    flow_routes, local_engine_guard, logs_stream_handler, queue_routes,
};

pub fn router(state: AppState) -> Router {
    let guarded_local_routes = Router::new()
        .route("/logs/stream", get(logs_stream_handler))
        .merge(engine_cloud_routes::routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            local_engine_guard,
        ));

    let telemetry = super::telemetry_routes::routes()
        .merge(queue_routes::external_routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            super::external_engine_guard,
        ));

    let operations = device_routes::routes()
        .merge(queue_routes::routes())
        .merge(flow_routes::routes());
    // Browser profiles can be reached indirectly through saved flows and queued runs.
    let operations = if state.system.settings().browser.enabled {
        operations
            .merge(device_routes::browser_routes())
            .layer(middleware::from_fn_with_state(
                state.clone(),
                local_engine_guard,
            ))
    } else {
        operations
    };

    base_public_routes()
        .merge(guarded_local_routes)
        .merge(telemetry)
        .merge(operations)
        .fallback(fallback_not_found)
        .with_state(state)
}
