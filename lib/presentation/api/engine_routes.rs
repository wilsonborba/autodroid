use axum::Router;

use crate::presentation::api::{AppState, base_routes, fallback_not_found};

pub fn router(state: AppState) -> Router {
    base_routes().fallback(fallback_not_found).with_state(state)
}
