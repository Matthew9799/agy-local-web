//! Workspace files, terminal WebSocket/run, Docker container controls, Git diff, and log tail routes.
//! Split 1:1 into `terminal`, `docker`, `files`, `git`, and `logs` (v5.22.0).

pub mod docker;
pub mod files;
pub mod git;
pub mod logs;
pub mod terminal;

use crate::AppState;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post, put};
use axum::Router;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/terminal/ws", get(terminal::terminal_ws_handler))
        .route("/api/terminal/run", post(terminal::terminal_run_handler))
        .route(
            "/api/docker/containers",
            get(docker::docker_containers_handler),
        )
        .route(
            "/api/docker/containers/:name/restart",
            post(docker::docker_restart_handler),
        )
        .route("/api/files", get(files::list_files_handler))
        .route("/api/files/read", get(files::read_file_handler))
        .route(
            "/api/files/write",
            put(files::write_file_handler).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/git/diff", get(git::git_diff_handler))
        .route("/api/logs/sources", get(logs::logs_sources_handler))
        .route("/api/logs/stream", get(logs::logs_stream_handler))
}
