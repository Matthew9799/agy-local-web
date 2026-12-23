//! Log sources and streaming tail routes. Split 1:1 from `workspace.rs` (v5.22.0).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::config::get_log_dir;

use super::super::common::{api_err, sse_response, ApiErr, RequireRoot};
use super::docker::valid_container_name;

pub(super) async fn logs_sources_handler(_auth: RequireRoot) -> Result<Json<Value>, ApiErr> {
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
pub(super) struct LogStreamQuery {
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

pub(super) async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Option<String> {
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

pub(super) async fn logs_stream_handler(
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
    use super::super::docker::valid_container_name;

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
