//! Terminal WebSocket and one-shot run routes. Split 1:1 from `workspace.rs` (v5.22.0).

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::get_rp_info;
use crate::config::get_default_workspace;
use crate::pty::handle_terminal_ws;
use crate::AppState;

use super::super::common::{api_err, ApiErr, RequireRoot};

#[derive(Deserialize)]
pub(super) struct TermWsQuery {
    #[serde(default)]
    cwd: String,
}

fn check_ws_origin(headers: &HeaderMap) -> Result<(), ApiErr> {
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !sfs.trim().eq_ignore_ascii_case("same-origin") {
            return Err(api_err(
                StatusCode::FORBIDDEN,
                "Cross-site WebSocket rejected",
            ));
        }
    }
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(api_err(StatusCode::FORBIDDEN, "Missing WebSocket Origin"));
    };
    let origin_norm = origin.trim_end_matches('/').to_ascii_lowercase();
    if let Ok(pinned) = std::env::var("AGY_WEB_ORIGIN") {
        let p = pinned.trim().trim_end_matches('/').to_ascii_lowercase();
        if !p.is_empty() {
            if origin_norm == p {
                return Ok(());
            }
            return Err(api_err(StatusCode::FORBIDDEN, "Origin mismatch"));
        }
    }
    let (_, expected) = get_rp_info(headers);
    if origin_norm == expected.to_ascii_lowercase() {
        return Ok(());
    }
    Err(api_err(StatusCode::FORBIDDEN, "WebSocket Origin mismatch"))
}

static PTY_SEMAPHORE: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(8));

pub(super) async fn terminal_ws_handler(
    _auth: RequireRoot,
    headers: HeaderMap,
    Query(q): Query<TermWsQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiErr> {
    check_ws_origin(&headers)?;
    let permit = PTY_SEMAPHORE.try_acquire().map_err(|_| {
        api_err(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many concurrent terminal sessions",
        )
    })?;
    Ok(ws.on_upgrade(move |socket| async move {
        let _permit = permit;
        handle_terminal_ws(socket, q.cwd).await;
    }))
}

pub(super) async fn terminal_run_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let cmd = body["command"].as_str().unwrap_or("").trim();
    if cmd.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Command is required"));
    }
    let cwd = body["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(get_default_workspace);
    let pool = st.manager.shell_pool.clone();
    let args = json!({"CommandLine": cmd, "Cwd": cwd, "WaitMsBeforeAsync": 30_000});
    let (out, _) = tokio::task::spawn_blocking(move || {
        crate::tools::execute_sync_fs_tool(
            "run_command",
            &args,
            &cwd,
            true,
            false,
            &pool,
            None,
            None,
        )
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "output": out})))
}
