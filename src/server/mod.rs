//! Full Axum HTTP + SSE + WebSocket router decomposed by domain.

mod auth;
mod common;
mod conversations;
mod library;
mod middleware;
mod ops;
mod proxy;
mod schedules;
mod settings;
mod static_assets;
mod subagents;
mod uploads;
mod workflows;
mod workspace;

use axum::extract::DefaultBodyLimit;
use axum::middleware as axum_mw;
use axum::Router;
use tower_http::compression::predicate::{NotForContentType, Predicate};
use tower_http::compression::CompressionLayer;

use crate::AppState;

pub use schedules::{execute_schedule_trigger, schedule_inflight};
pub use settings::validate_mutable_settings_keys_for_test;

pub fn build_router(state: AppState) -> Router {
    let compress_pred = NotForContentType::new("text/event-stream")
        .and(NotForContentType::new("application/octet-stream"));

    Router::new()
        .merge(static_assets::routes())
        .merge(auth::routes())
        .merge(proxy::routes())
        .merge(settings::routes())
        .merge(library::routes())
        .merge(uploads::routes())
        .merge(conversations::routes())
        .merge(subagents::routes())
        .merge(workflows::routes())
        .merge(workspace::routes())
        .merge(schedules::routes())
        .merge(ops::routes())
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(CompressionLayer::new().compress_when(compress_pred))
        .layer(axum_mw::from_fn(middleware::security_headers_mw))
        .with_state(state)
}
