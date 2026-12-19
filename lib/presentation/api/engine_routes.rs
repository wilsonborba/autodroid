use axum::Router;

use crate::presentation::api::{
    AppState, base_routes, device_routes, fallback_not_found, queue_routes,
};

pub fn router(state: AppState) -> Router {
    base_routes()
        .merge(device_routes::routes())
        .merge(queue_routes::routes())
        .fallback(fallback_not_found)
        .with_state(state)
}
