//! Subagent settings, launches, parallel batches, steering, retries, and synthesis routes.
//! Split 1:1 into `settings`, `list`, and `manage` (v5.23.0).

pub mod list;
pub mod manage;
pub mod settings;

use axum::routing::{get, post};
use axum::Router;

use crate::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/subagents/settings",
            get(settings::get_subagent_settings_handler)
                .put(settings::put_subagent_settings_handler),
        )
        .route("/api/subagents", get(list::list_subagents_handler))
        .route(
            "/api/conversations/:cid/subagents",
            post(manage::create_subagent_handler),
        )
        .route(
            "/api/conversations/:cid/subagents/batch",
            post(manage::create_subagent_batch_handler),
        )
        .route("/api/subagents/batches", get(list::list_batches_handler))
        .route(
            "/api/subagents/batches/:batch_id",
            get(list::get_batch_handler),
        )
        .route(
            "/api/subagents/batches/:batch_id/cancel",
            post(manage::cancel_batch_handler),
        )
        .route(
            "/api/subagents/batches/:batch_id/retry-failed",
            post(manage::retry_batch_handler),
        )
        .route("/api/subagents/:rid", get(list::get_subagent_handler))
        .route(
            "/api/subagents/:rid/steer",
            post(manage::steer_subagent_handler),
        )
        .route(
            "/api/subagents/:rid/retry",
            post(manage::retry_subagent_handler),
        )
        .route(
            "/api/subagents/:rid/cancel",
            post(manage::cancel_subagent_handler),
        )
        .route(
            "/api/subagents/:rid/synthesize",
            post(manage::synthesize_subagent_handler),
        )
}
