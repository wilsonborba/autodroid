use axum::Router;

use crate::presentation::api::{
    AppState, base_routes, device_routes, engine_cloud_routes, fallback_not_found, flow_routes,
    queue_routes,
};

pub fn router(state: AppState) -> Router {
    base_routes()
        .merge(device_routes::routes())
        .merge(queue_routes::routes())
        .merge(flow_routes::routes())
        .merge(engine_cloud_routes::routes())
        .fallback(fallback_not_found)
        .with_state(state)
}
