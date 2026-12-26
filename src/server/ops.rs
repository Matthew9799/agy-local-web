//! Host operations summary, fail2ban unban, admin scripts, and Postgres/file backups routes.

use std::net::IpAddr;
use std::process::Stdio;
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use uuid::Uuid;

use crate::agent::read_last_usage;
use crate::backups;
use crate::config::{get_disk_paths, get_scripts_dir};
use crate::util::env_csv;
use crate::AppState;

use super::common::{api_err, ApiErr, RequireRoot};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/ops/summary", get(ops_summary_handler))
        .route("/api/ops/fail2ban/unban", post(fail2ban_unban_handler))
        .route("/api/ops/run-script", post(ops_run_script_handler))
        .route("/api/backup/export", get(backup_export_handler))
        .route("/api/ops/file-backups", get(file_backup_status_handler))
        .route(
            "/api/ops/file-backups/sweep",
            post(file_backup_sweep_handler),
        )
}

async fn ops_summary_handler(_auth: RequireRoot) -> Result<Json<Value>, ApiErr> {
    let load_nums: Vec<f64> = std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .split_whitespace()
        .take(3)
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    let load = [
        (load_nums.first().copied().unwrap_or(0.0) * 100.0).round() / 100.0,
        (load_nums.get(1).copied().unwrap_or(0.0) * 100.0).round() / 100.0,
        (load_nums.get(2).copied().unwrap_or(0.0) * 100.0).round() / 100.0,
    ];

    let mut mem_total_kb = 0u64;
    let mut mem_avail_kb = 0u64;
    if let Ok(mi) = std::fs::read_to_string("/proc/meminfo") {
        for ln in mi.lines() {
            if let Some(rest) = ln.strip_prefix("MemTotal:") {
                mem_total_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = ln.strip_prefix("MemAvailable:") {
                mem_avail_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
        }
    }
    let gb_div = 1024.0_f64 * 1024.0;
    let total_gb = if mem_total_kb > 0 {
        ((mem_total_kb as f64 / gb_div) * 10.0).round() / 10.0
    } else {
        0.0
    };
    let used_gb = if mem_total_kb > 0 {
        (((mem_total_kb.saturating_sub(mem_avail_kb)) as f64 / gb_div) * 10.0).round() / 10.0
    } else {
        0.0
    };

    let mut disks = Vec::new();
    for dp in get_disk_paths() {
        if let Ok(Ok(out)) = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new("df")
                .args(["-P", "-B1", "--", &dp])
                .kill_on_drop(true)
                .output(),
        )
        .await
        {
            if out.status.success() {
                if let Some(line) = String::from_utf8_lossy(&out.stdout).lines().nth(1) {
                    let cols: Vec<&str> = line.split_whitespace().collect();
                    if cols.len() >= 5 {
                        let tot_b = cols[1].parse::<u64>().unwrap_or(0);
                        let used_b = cols[2].parse::<u64>().unwrap_or(0);
                        let div = (1024.0_f64).powi(3);
                        let tot_g = ((tot_b as f64 / div) * 10.0).round() / 10.0;
                        let used_g = ((used_b as f64 / div) * 10.0).round() / 10.0;
                        let pct = if tot_b > 0 {
                            ((used_b as f64 / tot_b as f64) * 1000.0).round() / 10.0
                        } else {
                            0.0
                        };
                        disks.push(json!({
                            "path": dp,
                            "used_gb": used_g,
                            "total_gb": tot_g,
                            "pct": pct,
                        }));
                    }
                }
            }
        }
    }

    let mut jails = Vec::new();
    if std::path::Path::new("/var/run/fail2ban/fail2ban.sock").exists() {
        if let Ok(Ok(out)) = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new("fail2ban-client")
                .arg("status")
                .kill_on_drop(true)
                .output(),
        )
        .await
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(jline) = txt
                .lines()
                .find_map(|l| l.split_once("Jail list:").map(|(_, r)| r))
            {
                for jn in jline.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(Ok(jout)) = tokio::time::timeout(
                        Duration::from_secs(10),
                        Command::new("fail2ban-client")
                            .args(["status", jn])
                            .kill_on_drop(true)
                            .output(),
                    )
                    .await
                    {
                        let jtxt = String::from_utf8_lossy(&jout.stdout);
                        let ips: Vec<String> = jtxt
                            .lines()
                            .find_map(|l| l.split_once("Banned IP list:").map(|(_, r)| r))
                            .map(|r| r.split_whitespace().map(str::to_string).collect())
                            .unwrap_or_default();
                        jails.push(json!({
                            "name": jn,
                            "banned_count": ips.len(),
                            "banned_ips": ips,
                        }));
                    }
                }
            }
        }
    }

    let mut scripts = Vec::new();
    if let Some(sdir) = get_scripts_dir() {
        for (sname, label, log_src) in [
            ("server_audit.sh", "Server Audit", "file:audit.log"),
            ("weekly-library-scan.sh", "Library Scan", "file:weekly.log"),
        ] {
            if sdir.join(sname).is_file() {
                scripts.push(json!({
                    "script": sname,
                    "label": label,
                    "log_source": log_src,
                }));
            }
        }
    }

    Ok(Json(json!({
        "load": load,
        "ram": {
            "used_gb": used_gb,
            "total_gb": total_gb,
        },
        "disks": disks,
        "fail2ban": jails,
        "scripts": scripts,
        "last_usage": read_last_usage().map(|(_, v)| v),
    })))
}

async fn fail2ban_unban_handler(
    _auth: RequireRoot,
    Json(body): Json<crate::contracts::Fail2BanUnbanReq>,
) -> Result<Json<Value>, ApiErr> {
    let jail = body.jail.as_deref().unwrap_or("sshd").trim();
    if jail.is_empty()
        || jail.len() > 64
        || jail.starts_with('-')
        || !jail
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Invalid fail2ban jail name",
        ));
    }
    let ip_raw = body.ip.as_deref().unwrap_or("").trim();
    let parsed_ip: IpAddr = ip_raw
        .parse()
        .map_err(|_| api_err(StatusCode::BAD_REQUEST, "Invalid IP address"))?;
    let ip_str = parsed_ip.to_string();
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new("fail2ban-client")
            .args(["set", jail, "unbanip", &ip_str])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| api_err(StatusCode::GATEWAY_TIMEOUT, "fail2ban-client timed out"))?
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": out.status.success(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    })))
}

async fn ops_run_script_handler(
    _auth: RequireRoot,
    Json(body): Json<crate::contracts::OpsRunScriptReq>,
) -> Result<Json<Value>, ApiErr> {
    let name = body
        .script
        .as_deref()
        .or(body.name.as_deref())
        .unwrap_or("")
        .trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid script name"));
    }
    let mut allowed = vec![
        "server_audit.sh".to_string(),
        "weekly-library-scan.sh".to_string(),
    ];
    allowed.extend(env_csv("AGY_ALLOWED_SCRIPTS"));
    if !allowed.iter().any(|s| s == name) {
        return Err(api_err(StatusCode::FORBIDDEN, "Script is not allowlisted"));
    }
    let Some(sdir) = get_scripts_dir() else {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "Scripts directory not configured",
        ));
    };
    let sdir_canon = std::fs::canonicalize(&sdir)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "Scripts directory not found"))?;
    let path = sdir_canon.join(name);
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "Script not found"))?;
    if meta.file_type().is_symlink() {
        return Err(api_err(StatusCode::FORBIDDEN, "Refusing symlinked script"));
    }
    let resolved = std::fs::canonicalize(&path)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "Script not found"))?;
    if !resolved.starts_with(&sdir_canon) || !resolved.is_file() {
        return Err(api_err(StatusCode::FORBIDDEN, "Invalid script path"));
    }
    // v5.5.0 hardening: audit-log every allowlisted script execution.
    tracing::info!(target: "agy::audit", script = %name, path = %resolved.display(), "ops run-script executed");
    const MAX_SCRIPT_OUT: usize = 256 * 1024;
    let mut cmd = Command::new("/bin/bash");
    cmd.arg("--").arg(&resolved).env_clear();
    for var in [
        "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "TMPDIR", "TZ",
    ] {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let child_pid = child.id();
    #[cfg(unix)]
    struct ScriptPgidGuard(Option<u32>);
    #[cfg(unix)]
    impl Drop for ScriptPgidGuard {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                if pid > 1 && pid <= i32::MAX as u32 {
                    // SAFETY: `pid` is validated in `2..=i32::MAX`; `-pid`
                    // signals only this spawned script's own process group.
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    let mut pgid_guard = ScriptPgidGuard(child_pid);
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    async fn drain_capped<R: tokio::io::AsyncRead + Unpin>(
        mut reader: Option<R>,
        cap: usize,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut scratch = [0u8; 8192];
        if let Some(ref mut r) = reader {
            while let Ok(n) = r.read(&mut scratch).await {
                if n == 0 {
                    break;
                }
                if out.len() < cap {
                    let take = n.min(cap - out.len());
                    out.extend_from_slice(&scratch[..take]);
                }
            }
        }
        out
    }
    let run_res = tokio::time::timeout(Duration::from_secs(120), async {
        let (stdout, stderr, status) = tokio::join!(
            drain_capped(stdout_pipe, MAX_SCRIPT_OUT),
            drain_capped(stderr_pipe, MAX_SCRIPT_OUT),
            child.wait()
        );
        status.map(|st| (st, stdout, stderr))
    })
    .await;
    let run_res = match run_res {
        Ok(r) => {
            #[cfg(unix)]
            {
                pgid_guard.0 = None;
            }
            r
        }
        Err(_) => {
            #[cfg(unix)]
            drop(pgid_guard);
            let _ = child.kill().await;
            return Err(api_err(
                StatusCode::GATEWAY_TIMEOUT,
                "Script timed out after 120s",
            ));
        }
    }
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let (status, stdout, stderr) = run_res;
    Ok(Json(json!({
        "ok": status.success(),
        "exit_code": status.code(),
        "stdout": String::from_utf8_lossy(&stdout).into_owned(),
        "stderr": String::from_utf8_lossy(&stderr).into_owned(),
    })))
}

async fn backup_export_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Response, ApiErr> {
    let tmp = st
        .db
        .db_dir()
        .join(format!(".agy_backup_{}.json", Uuid::new_v4().simple()));
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    struct CancelAndCleanup(
        std::path::PathBuf,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    );
    impl Drop for CancelAndCleanup {
        fn drop(&mut self) {
            self.1.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::fs::remove_file(&self.0);
        }
    }
    // Construct guard BEFORE spawn_blocking so client disconnect cancels rename & removes temp file.
    let cleanup = CancelAndCleanup(tmp.clone(), cancelled.clone());
    let db_c = st.db.clone();
    let tmp_for_backup = tmp.clone();
    let cancelled_bg = cancelled.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        db_c.backup_pg_to_file_cancellable(&tmp_for_backup, Some(&cancelled_bg))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let file = tokio::fs::File::open(&tmp)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    // Stream from disk so large Postgres snapshot backups never buffer whole in RAM.
    let reader = tokio_util::io::ReaderStream::new(file);
    let stream = async_stream::stream! {
        let _cleanup = cleanup;
        futures_util::pin_mut!(reader);
        while let Some(chunk) = futures_util::StreamExt::next(&mut reader).await {
            yield chunk;
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"agy_local_backup.json\"".to_string(),
            ),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

async fn file_backup_status_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let db = st.db.clone();
    let status = tokio::task::spawn_blocking(move || backups::backup_status(&db))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(status))
}

async fn file_backup_sweep_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let removed = tokio::task::spawn_blocking({
        let db = st.db.clone();
        move || backups::sweep_backups(&db)
    })
    .await
    .unwrap_or(0);
    Ok(Json(json!({"ok": true, "removed_sets": removed})))
}
