//! Host operations summary, fail2ban unban, admin scripts, self-update, and SQLite/file backups routes.

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::process::Command;
use uuid::Uuid;

use crate::agent::read_last_usage;
use crate::backups;
use crate::config::{get_disk_paths, get_scripts_dir};
use crate::AppState;

use super::common::{api_err, ApiErr, AuthSession};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/ops/summary", get(ops_summary_handler))
        .route("/api/ops/fail2ban/unban", post(fail2ban_unban_handler))
        .route("/api/ops/run-script", post(ops_run_script_handler))
        .route("/api/ops/self-update", post(ops_self_update_handler))
        .route("/api/backup/export", get(backup_export_handler))
        .route("/api/ops/file-backups", get(file_backup_status_handler))
        .route("/api/ops/file-backups/sweep", post(file_backup_sweep_handler))
}

async fn ops_summary_handler(_auth: AuthSession) -> Result<Json<Value>, ApiErr> {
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
                mem_total_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(rest) = ln.strip_prefix("MemAvailable:") {
                mem_avail_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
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
        if let Ok(out) = Command::new("df").args(["-B1", &dp]).output().await {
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
        if let Ok(out) = Command::new("fail2ban-client").arg("status").output().await {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(jline) = txt.lines().find_map(|l| l.split_once("Jail list:").map(|(_, r)| r)) {
                for jn in jline.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(jout) = Command::new("fail2ban-client").args(["status", jn]).output().await {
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
    _auth: AuthSession,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let jail = body["jail"].as_str().unwrap_or("sshd");
    let ip = body["ip"].as_str().unwrap_or("");
    let out = Command::new("fail2ban-client")
        .args(["set", jail, "unbanip", ip])
        .output()
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": out.status.success(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    })))
}

async fn ops_run_script_handler(
    _auth: AuthSession,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let name = body["script"]
        .as_str()
        .or_else(|| body["name"].as_str())
        .unwrap_or("")
        .trim();
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid script name"));
    }
    let Some(sdir) = get_scripts_dir() else {
        return Err(api_err(StatusCode::NOT_FOUND, "Scripts directory not configured"));
    };
    let path = sdir.join(name);
    if !path.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Script not found"));
    }
    let out = Command::new("/bin/bash")
        .arg(&path)
        .output()
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": out.status.success(),
        "exit_code": out.status.code(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    })))
}

async fn ops_self_update_handler(_auth: AuthSession) -> Result<Json<Value>, ApiErr> {
    let cmd = "cd /home/matt/agy-local-web 2>/dev/null || cd .; bash scripts/self_update.sh";
    tokio::spawn(async move {
        let _ = Command::new("/bin/bash").args(["-c", cmd]).status().await;
    });
    Ok(Json(json!({"ok": true, "message": "Self-update started"})))
}

async fn backup_export_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Response, ApiErr> {
    let tmp = std::env::temp_dir().join(format!("agy_backup_{}.db", Uuid::new_v4().simple()));
    st.db
        .backup_sqlite_to_file(&tmp)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let bytes = std::fs::read(&tmp)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let _ = std::fs::remove_file(&tmp);
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-sqlite3".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"agy_local_backup.db\"".to_string(),
            ),
        ],
        bytes,
    )
        .into_response())
}

async fn file_backup_status_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(backups::backup_status(&st.db)))
}

async fn file_backup_sweep_handler(
    _auth: AuthSession,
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
