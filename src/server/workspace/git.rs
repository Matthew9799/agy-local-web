//! Git status/diff route. Split 1:1 from `workspace.rs` (v5.22.0).

use std::process::Stdio;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::config::get_default_workspace;
use crate::AppState;

use super::super::common::{api_err, ApiErr, RequireRoot};
use super::files::files_confine;

#[derive(Deserialize)]
pub(super) struct GitDiffQuery {
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    path: String,
}

pub(super) async fn run_git_capped(ws: &str, args: &[&str]) -> Option<String> {
    const MAX_GIT_BYTES: usize = 2 * 1024 * 1024;
    let mut child = Command::new("git")
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.pager=cat",
            "-c",
            "diff.external=",
            "-c",
            "protocol.allow=never",
            "--no-optional-locks",
            "-C",
            ws,
        ])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let read_fut = async {
            let mut buf = Vec::new();
            let mut scratch = [0u8; 8192];
            while let Ok(n) = stdout.read(&mut scratch).await {
                if n == 0 {
                    break;
                }
                if buf.len() < MAX_GIT_BYTES {
                    let take = n.min(MAX_GIT_BYTES - buf.len());
                    buf.extend_from_slice(&scratch[..take]);
                }
            }
            buf
        };
        let (buf, _) = tokio::join!(read_fut, child.wait());
        String::from_utf8_lossy(&buf).into_owned()
    })
    .await
    .ok()
}

pub(super) async fn git_diff_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Query(q): Query<GitDiffQuery>,
) -> Result<Json<Value>, ApiErr> {
    let req_ws = if !q.workspace.trim().is_empty() {
        q.workspace.trim()
    } else {
        q.path.trim()
    };
    let ws = if req_ws.is_empty() {
        get_default_workspace()
    } else {
        files_confine(&st.db, req_ws, false)?.display().to_string()
    };
    if ws.starts_with('-') {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid workspace path"));
    }
    let status = run_git_capped(&ws, &["status", "--short"])
        .await
        .unwrap_or_default();
    let diff = run_git_capped(&ws, &["diff", "--no-ext-diff", "--no-textconv"])
        .await
        .unwrap_or_default();
    Ok(Json(json!({
        "workspace": ws,
        "status": status,
        "diff": diff,
    })))
}
