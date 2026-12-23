//! Docker container list and restart routes. Split 1:1 from `workspace.rs` (v5.22.0).

use std::time::Duration;

use axum::extract::Path as AxumPath;
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};
use tokio::process::Command;

use super::super::common::{api_err, ApiErr, RequireRoot};

pub(super) async fn docker_containers_handler(_auth: RequireRoot) -> Result<Json<Value>, ApiErr> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new("docker")
            .args(["ps", "-a", "--format", "{{json .}}"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()
    .and_then(Result::ok);
    let mut containers = Vec::new();
    if let Some(o) = out {
        if o.status.success() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    containers.push(v);
                }
            }
        }
    }
    Ok(Json(json!({"containers": containers})))
}

/// Validate a Docker container name before passing it to `docker` CLI commands
/// (rejects empty names, leading `-` or `.` flags/dot-segments, and unsafe characters).
pub(super) fn valid_container_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

pub(super) async fn docker_restart_handler(
    _auth: RequireRoot,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !valid_container_name(&name) {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid container name"));
    }
    let out = tokio::time::timeout(
        Duration::from_secs(60),
        Command::new("docker")
            .args(["restart", &name])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| api_err(StatusCode::GATEWAY_TIMEOUT, "docker restart timed out"))?
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !out.status.success() {
        return Err(api_err(
            StatusCode::BAD_GATEWAY,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(Json(json!({"ok": true, "container": name})))
}
