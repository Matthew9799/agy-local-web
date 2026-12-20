//! Workspace files, terminal WebSocket/run, Docker container controls, Git diff, and log tail routes.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io::Read;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::auth::get_rp_info;
use crate::config::{get_default_workspace, get_default_workspaces, get_log_dir};
use crate::db::Database;
use crate::pty::handle_terminal_ws;
use crate::tools::canonicalize_partial_strict;
use crate::util::env_truthy;
use crate::AppState;

use super::common::{api_err, sse_response, ApiErr, RequireRoot};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/terminal/ws", get(terminal_ws_handler))
        .route("/api/terminal/run", post(terminal_run_handler))
        .route("/api/docker/containers", get(docker_containers_handler))
        .route(
            "/api/docker/containers/:name/restart",
            post(docker_restart_handler),
        )
        .route("/api/files", get(list_files_handler))
        .route("/api/files/read", get(read_file_handler))
        .route(
            "/api/files/write",
            put(write_file_handler).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/git/diff", get(git_diff_handler))
        .route("/api/logs/sources", get(logs_sources_handler))
        .route("/api/logs/stream", get(logs_stream_handler))
}

#[derive(Deserialize)]
struct TermWsQuery {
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

async fn terminal_ws_handler(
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

async fn terminal_run_handler(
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

async fn docker_containers_handler(_auth: RequireRoot) -> Result<Json<Value>, ApiErr> {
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
pub(crate) fn valid_container_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

async fn docker_restart_handler(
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

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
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
    if !for_write {
        if let Ok(c) = std::fs::canonicalize(crate::skills::get_shared_skills_dir(db.db_dir())) {
            allowed.push(c);
        }
    }
    let resolved = canonicalize_partial_strict(&p)
        .map_err(|_| api_err(StatusCode::FORBIDDEN, "Refusing unresolvable path"))?;
    if !allowed.iter().any(|root| resolved.starts_with(root)) {
        let detail = if for_write {
            format!(
                "Refusing to write outside the configured workspaces: {}",
                resolved.display()
            )
        } else {
            format!(
                "Refusing to read outside the configured workspaces: {}",
                resolved.display()
            )
        };
        return Err(api_err(StatusCode::FORBIDDEN, detail));
    }
    Ok(resolved)
}

pub(crate) fn files_confine(db: &Database, raw: &str, for_write: bool) -> Result<PathBuf, ApiErr> {
    if env_truthy("AGY_FILES_UNRESTRICTED") {
        // Review fix v5.5.9 (P2-6): this env var re-enables arbitrary
        // absolute-path file access over HTTP. Loud, once-per-process warning
        // so an operator can never miss that confinement is off.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "AGY_FILES_UNRESTRICTED is set: file API confinement is DISABLED — \
                 absolute paths outside the configured workspaces are served. \
                 This is an escape hatch for trusted environments only."
            );
        });
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
        }
        return Ok(PathBuf::from(trimmed));
    }
    confine_files_path(db, raw, for_write)
}

async fn list_files_handler(
    _auth: RequireRoot,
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
    let dir_c = dir.clone();
    let entries = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let mut entries = Vec::new();
        let rd = std::fs::read_dir(&dir_c).map_err(|e| e.to_string())?;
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
            bd.cmp(&ad)
                .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
        });
        Ok(entries)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(
        json!({"path": dir.display().to_string(), "entries": entries}),
    ))
}

async fn read_file_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Query(q): Query<PathQuery>,
) -> Result<Json<Value>, ApiErr> {
    let p = files_confine(&st.db, q.path.trim(), false)?;
    let p_c = p.clone();
    let (binary, content) =
        tokio::task::spawn_blocking(move || -> Result<(bool, String), ApiErr> {
            let f = std::fs::File::open(&p_c)
                .map_err(|_| api_err(StatusCode::NOT_FOUND, "File not found"))?;
            let meta = f
                .metadata()
                .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if !meta.is_file() {
                return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
            }
            const MAX_READ: usize = 2_000_000;
            if meta.len() > MAX_READ as u64 {
                return Err(api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "File too large (>2MB)",
                ));
            }
            let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
            f.take((MAX_READ + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if bytes.len() > MAX_READ {
                return Err(api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "File too large (>2MB)",
                ));
            }
            if bytes.contains(&0) {
                return Ok((true, String::new()));
            }
            Ok((false, String::from_utf8_lossy(&bytes).into_owned()))
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    Ok(Json(json!({
        "path": p.display().to_string(),
        "binary": binary,
        "content": content,
    })))
}

async fn write_file_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let path_str = body["path"].as_str().unwrap_or("").trim();
    if path_str.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
    }
    let Some(content) = body["content"].as_str() else {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "content field must be a string",
        ));
    };
    let p = files_confine(&st.db, path_str, true)?;
    // Review fix (P2): record a pre-write backup before overwriting/deleting
    // existing content, matching the agent file-edit safety pipeline.
    let db_c = st.db.clone();
    let p_c = p.clone();
    let content_w = content.to_string();
    let p_w = p.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        const MAX_PREWRITE_BACKUP_BYTES: u64 = 8 * 1024 * 1024;
        if let Ok(md) = std::fs::symlink_metadata(&p_c) {
            if md.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Refusing to overwrite symlink",
                ));
            }
            if md.file_type().is_file() && md.len() <= MAX_PREWRITE_BACKUP_BYTES {
                if let Ok(f) = std::fs::File::open(&p_c) {
                    let mut buf = Vec::new();
                    if f.take(MAX_PREWRITE_BACKUP_BYTES + 1)
                        .read_to_end(&mut buf)
                        .is_ok()
                        && buf.len() as u64 <= MAX_PREWRITE_BACKUP_BYTES
                    {
                        if let Ok(old) = String::from_utf8(buf) {
                            let _ = crate::backups::record_backup(
                                &db_c,
                                "ui-editor",
                                "edit",
                                "overwrite",
                                &p_c,
                                Some(&old),
                                None,
                            );
                        }
                    }
                }
            }
        }
        if let Some(parent) = p_w.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&p_w)?;
        std::io::Write::write_all(&mut file, content_w.as_bytes())
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(
        json!({"ok": true, "path": p.display().to_string(), "size": content.len()}),
    ))
}

#[derive(Deserialize)]
struct GitDiffQuery {
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    path: String,
}

async fn run_git_capped(ws: &str, args: &[&str]) -> Option<String> {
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

async fn git_diff_handler(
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

async fn logs_sources_handler(_auth: RequireRoot) -> Result<Json<Value>, ApiErr> {
    let mut sources = tokio::task::spawn_blocking(|| {
        let mut sources = BTreeMap::new();
        let log_dir = get_log_dir();
        if let Ok(rd) = std::fs::read_dir(&log_dir) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    let name = e.file_name().to_string_lossy().into_owned();
                    sources.insert(
                        format!("file:{name}"),
                        json!({"id": format!("file:{name}"), "label": name, "type": "file", "path": e.path().display().to_string()}),
                    );
                }
            }
        }
        sources
    })
    .await
    .unwrap_or_default();
    if let Ok(Ok(out)) = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new("docker")
            .args(["ps", "--format", "{{.Names}}"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    {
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
    Ok(Json(
        json!({"sources": sources.into_values().collect::<Vec<_>>()}),
    ))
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
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "Refusing to tail outside the log directory",
        ));
    }
    Ok(resolved)
}

const MAX_LOG_STREAMS: usize = 16;
const MAX_LOG_LINE_BYTES: usize = 64 * 1024;

static LOG_STREAM_SEMAPHORE: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(MAX_LOG_STREAMS));

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Option<String> {
    let mut out = Vec::new();
    let mut truncated = false;
    loop {
        let buf = reader.fill_buf().await.ok()?;
        if buf.is_empty() {
            if out.is_empty() {
                return None;
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if !truncated {
                let take = pos.min(MAX_LOG_LINE_BYTES.saturating_sub(out.len()));
                out.extend_from_slice(&buf[..take]);
            }
            reader.consume(pos + 1);
            break;
        }
        let avail = buf.len();
        if !truncated {
            let rem = MAX_LOG_LINE_BYTES.saturating_sub(out.len());
            if rem == 0 {
                truncated = true;
            } else {
                let take = avail.min(rem);
                out.extend_from_slice(&buf[..take]);
                if take < avail {
                    truncated = true;
                }
            }
        }
        reader.consume(avail);
    }
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

async fn logs_stream_handler(
    _auth: RequireRoot,
    Query(q): Query<LogStreamQuery>,
) -> Result<Response, ApiErr> {
    let permit = LOG_STREAM_SEMAPHORE.try_acquire().map_err(|_| {
        api_err(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many concurrent log streams",
        )
    })?;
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
                .args(["-n", &tail.to_string(), "-f", "--"])
                .arg(&p)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
        } else {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid log source"));
        };
    let mut child =
        spawned.map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(128);
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut r = BufReader::new(stdout);
            while let Some(line) = read_bounded_line(&mut r).await {
                if tx_out.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            let mut r = BufReader::new(stderr);
            while let Some(line) = read_bounded_line(&mut r).await {
                if tx_err.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    let sse = async_stream::stream! {
        let _permit = permit;
        let mut child = child;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => {
                    yield Ok::<_, Infallible>(
                        axum::response::sse::Event::default()
                            .event("ping")
                            .data("{}")
                    );
                }
                maybe_line = rx.recv() => {
                    match maybe_line {
                        Some(line) => {
                            yield Ok::<_, Infallible>(
                                axum::response::sse::Event::default()
                                    .event("log")
                                    .data(json!({"line": line}).to_string())
                            );
                        }
                        None => break,
                    }
                }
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
