//! File uploads, SVG attachment hardening, and conversation artifacts CRUD routes.
//! Split 1:1 into `artifacts`, `upload`, `shared`, and `download` (v5.22.0).

pub mod artifacts;
pub mod download;
pub mod shared;
pub mod upload;

use crate::AppState;
use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, post};
use axum::Router;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/artifacts",
            get(artifacts::list_artifacts_handler).post(artifacts::create_artifact_handler),
        )
        .route(
            "/api/artifacts/:aid",
            delete(artifacts::delete_artifact_handler),
        )
        .route(
            "/api/uploads",
            // Review fix v5.5.9 (P1): multipart parts are now spooled to disk
            // while streaming (see upload_file_handler) so at most one chunk
            // per request is ever held in memory; DefaultBodyLimit still caps
            // the total request at 64 MB.
            post(upload::upload_file_handler).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/uploads/:fname/preview",
            get(upload::preview_upload_handler),
        )
        .route(
            "/api/uploads/:fname",
            get(download::download_upload_handler),
        )
        .route(
            "/api/shared/:fname/preview",
            get(shared::preview_shared_handler),
        )
        .route("/api/shared/:fname", get(shared::download_shared_handler))
}
