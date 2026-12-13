//! Workspace files, terminal WebSocket/run, Docker container controls, Git diff, and log tail routes.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::UNIX_EPOCH;

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::config::{get_default_workspace, get_default_workspaces, get_log_dir};
use crate::db::Database;
use crate::pty::handle_terminal_ws;
use crate::util::env_truthy;
use crate::AppState;

use super::common::{api_err, sse_response, ApiErr, AuthSession};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/terminal/ws", get(terminal_ws_handler))
        .route("/api/terminal/run", post(terminal_run_handler))
        .route("/api/docker/containers", get(docker_containers_handler))
        .route("/api/docker/containers/:name/restart", post(docker_restart_handler))
        .route("/api/files", get(list_files_handler))
        .route("/api/files/read", get(read_file_handler))
        .route("/api/files/write", put(write_file_handler))
        .route("/api/git/diff", get(git_diff_handler))
        .route("/api/logs/sources", get(logs_sources_handler))
        .route("/api/logs/stream", get(logs_stream_handler))
}

#[derive(Deserialize)]
struct TermWsQuery {
    #[serde(default)]
    cwd: String,
}

async fn terminal_ws_handler(
    _auth: AuthSession,
    Query(q): Query<TermWsQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiErr> {
    Ok(ws.on_upgrade(move |socket| handle_terminal_ws(socket, q.cwd)))
}

async fn terminal_run_handler(
    _auth: AuthSession,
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
        crate::tools::execute_sync_fs_tool("run_command", &args, &cwd, true, false, &pool, None, None)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "output": out})))
}

async fn docker_containers_handler(_auth: AuthSession) -> Result<Json<Value>, ApiErr> {
    let out = Command::new("docker")
        .args(["ps", "-a", "--format", "{{json .}}"])
        .output()
        .await;
    let mut containers = Vec::new();
    if let Ok(o) = out {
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
pub(crate) fn valid_container_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

async fn docker_restart_handler(
    _auth: AuthSession,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !valid_container_name(&name) {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid container name"));
    }
    let out = Command::new("docker")
        .args(["restart", &name])
        .output()
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !out.status.success() {
        return Err(api_err(
            StatusCode::BAD_GATEWAY,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(Json(json!({"ok": true, "container": name})))
}

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_partial(target: &Path) -> PathBuf {
    if target.exists() {
        return std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    }
    let mut tail = Vec::new();
    let mut cur = target;
    while !cur.exists() {
        match cur.components().next_back() {
            Some(Component::Normal(seg)) => tail.push(seg.to_os_string()),
            Some(Component::ParentDir) => tail.push(std::ffi::OsString::from("..")),
            Some(Component::CurDir) => {}
            _ => break,
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => break,
        }
    }
    let base = if cur.exists() {
        std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf())
    } else {
        PathBuf::new()
    };
    let mut combined = base;
    for comp in tail.into_iter().rev() {
        combined.push(comp);
    }
    lexical_normalize(&combined)
}

fn confine_files_path(db: &Database, raw: &str, for_write: bool) -> Result<PathBuf, ApiErr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
    }
    let p = if trimmed.starts_with('~') {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(trimmed.trim_start_matches("~/").trim_start_matches('~'))
    } else {
        PathBuf::from(trimmed)
    };
    let p = if p.is_absolute() {
        p
    } else {
        PathBuf::from(get_default_workspace()).join(p)
    };

    let mut allowed: Vec<PathBuf> = Vec::new();
    let mut roots: Vec<String> = get_default_workspaces();
    let def_ws = get_default_workspace();
    if !roots.contains(&def_ws) {
        roots.push(def_ws);
    }
    for ws in roots {
        if let Ok(c) = std::fs::canonicalize(&ws) {
            if !allowed.contains(&c) {
                allowed.push(c);
            }
        }
    }
    if let Ok(c) = std::fs::canonicalize(crate::skills::get_shared_skills_dir(db.db_dir())) {
        allowed.push(c);
    }
    let resolved = canonicalize_partial(&p);
    if !allowed.iter().any(|root| resolved.starts_with(root)) {
        let detail = if for_write {
            format!("Refusing to write outside the configured workspaces: {}", resolved.display())
        } else {
            format!("Refusing to read outside the configured workspaces: {}", resolved.display())
        };
        return Err(api_err(StatusCode::FORBIDDEN, detail));
    }
    Ok(resolved)
}

pub(crate) fn files_confine(db: &Database, raw: &str, for_write: bool) -> Result<PathBuf, ApiErr> {
    if env_truthy("AGY_FILES_UNRESTRICTED") {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
        }
        return Ok(PathBuf::from(trimmed));
    }
    confine_files_path(db, raw, for_write)
}

async fn list_files_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<PathQuery>,
) -> Result<Json<Value>, ApiErr> {
    let dir = if q.path.trim().is_empty() {
        PathBuf::from(get_default_workspace())
    } else {
        files_confine(&st.db, q.path.trim(), false)?
    };
    if !dir.is_dir() {
        return Err(api_err(StatusCode::NOT_FOUND, "Directory not found"));
    }
    let mut entries = Vec::new();
    let rd = std::fs::read_dir(&dir)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        entries.push(json!({
            "name": name,
            "path": entry.path().display().to_string(),
            "is_dir": is_dir,
            "size": size,
            "mtime": mtime,
        }));
    }
    entries.sort_by(|a, b| {
        let ad = a["is_dir"].as_bool().unwrap_or(false);
        let bd = b["is_dir"].as_bool().unwrap_or(false);
        bd.cmp(&ad).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    Ok(Json(json!({"path": dir.display().to_string(), "entries": entries})))
}

async fn read_file_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<PathQuery>,
) -> Result<Json<Value>, ApiErr> {
    let p = files_confine(&st.db, q.path.trim(), false)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let meta = std::fs::metadata(&p)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if meta.len() > 2_000_000 {
        return Err(api_err(StatusCode::PAYLOAD_TOO_LARGE, "File too large (>2MB)"));
    }
    let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if bytes.contains(&0) {
        return Ok(Json(json!({"path": p.display().to_string(), "binary": true, "content": ""})));
    }
    Ok(Json(json!({
        "path": p.display().to_string(),
        "binary": false,
        "content": String::from_utf8_lossy(&bytes),
    })))
}

async fn write_file_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let path_str = body["path"].as_str().unwrap_or("").trim();
    if path_str.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
    }
    let content = body["content"].as_str().unwrap_or("");
    let p = files_confine(&st.db, path_str, true)?;
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&p, content).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "path": p.display().to_string(), "size": content.len()})))
}

#[derive(Deserialize)]
struct GitDiffQuery {
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    path: String,
}

async fn git_diff_handler(
    _auth: AuthSession,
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
        files_confine(&st.db, req_ws, false)?
            .display()
            .to_string()
    };
    let status_out = Command::new("git")
        .args(["-C", &ws, "status", "--short"])
        .output()
        .await;
    let diff_out = Command::new("git")
        .args(["-C", &ws, "diff"])
        .output()
        .await;
    Ok(Json(json!({
        "workspace": ws,
        "status": status_out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default(),
        "diff": diff_out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default(),
    })))
}

async fn logs_sources_handler(_auth: AuthSession) -> Result<Json<Value>, ApiErr> {
    let mut sources = BTreeMap::new();
    let log_dir = get_log_dir();
    if let Ok(rd) = std::fs::read_dir(&log_dir) {
        for e in rd.flatten() {
            if e.path().is_file() {
                let name = e.file_name().to_string_lossy().into_owned();
                sources.insert(
                    format!("file:{name}"),
                    json!({"id": format!("file:{name}"), "label": name, "type": "file", "path": e.path().display().to_string()}),
                );
            }
        }
    }
    if let Ok(out) = Command::new("docker").args(["ps", "--format", "{{.Names}}"]).output().await {
        if out.status.success() {
            for ln in String::from_utf8_lossy(&out.stdout).lines() {
                let n = ln.trim();
                if !n.is_empty() {
                    sources.insert(
                        format!("docker:{n}"),
                        json!({"id": format!("docker:{n}"), "label": format!("container:{n}"), "type": "docker", "container": n}),
                    );
                }
            }
        }
    }
    Ok(Json(json!({"sources": sources.into_values().collect::<Vec<_>>()})))
}

#[derive(Deserialize)]
struct LogStreamQuery {
    source: String,
    #[serde(default = "default_tail")]
    tail: usize,
}
fn default_tail() -> usize {
    120
}

fn confine_log_path(raw: &str) -> Result<PathBuf, ApiErr> {
    let name = raw.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid log file name"));
    }
    let log_dir = get_log_dir();
    let dir_canon = std::fs::canonicalize(&log_dir)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "Log directory not found"))?;
    let resolved = std::fs::canonicalize(dir_canon.join(name))
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "Log file not found"))?;
    if !resolved.starts_with(&dir_canon) || !resolved.is_file() {
        return Err(api_err(StatusCode::FORBIDDEN, "Refusing to tail outside the log directory"));
    }
    Ok(resolved)
}

async fn logs_stream_handler(
    _auth: AuthSession,
    Query(q): Query<LogStreamQuery>,
) -> Result<Response, ApiErr> {
    let src = q.source.clone();
    let tail = q.tail.clamp(10, 500);
    let spawned: Result<tokio::process::Child, std::io::Error> =
        if let Some(cname) = src.strip_prefix("docker:") {
            if !valid_container_name(cname) {
                return Err(api_err(StatusCode::BAD_REQUEST, "Invalid container name"));
            }
            Command::new("docker")
                .args(["logs", "--tail", &tail.to_string(), "-f", cname])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
        } else if let Some(fname) = src.strip_prefix("file:") {
            let p = confine_log_path(fname)?;
            Command::new("tail")
                .args(["-n", &tail.to_string(), "-f", &p.display().to_string()])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
        } else {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid log source"));
        };
    let child = spawned.map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let sse = async_stream::stream! {
        let mut child = child;
        if let Some(stdout) = child.stdout.take() {
            let mut r = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = r.next_line().await {
                yield Ok::<_, Infallible>(
                    axum::response::sse::Event::default()
                        .event("log")
                        .data(json!({"line": line}).to_string())
                );
            }
        }
        let _ = child.kill().await;
    };
    Ok(sse_response(sse))
}

#[cfg(test)]
mod tests {
    use super::valid_container_name;

    #[test]
    fn container_name_validation_blocks_flag_injection() {
        assert!(valid_container_name("agy-local-web"));
        assert!(valid_container_name("my_app.1"));
        assert!(!valid_container_name(""));
        assert!(!valid_container_name("-all"));
        assert!(!valid_container_name("--help"));
        assert!(!valid_container_name(".hidden"));
        assert!(!valid_container_name("bad/name"));
    }
}

