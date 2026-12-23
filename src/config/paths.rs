//! Path / environment helpers (workspaces, dirs, host-exec detection, loopback rewrite).
//! Split 1:1 from `config.rs` (v5.23.0).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use crate::util::{env_csv, lock_unpoison};

static HOST_EXEC_CACHE: OnceLock<Mutex<Option<bool>>> = OnceLock::new();

pub fn get_default_workspaces() -> Vec<String> {
    let env_items = env_csv("AGY_WORKSPACES");
    if !env_items.is_empty() {
        return env_items;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    // Review fix (P2): no machine-specific fallbacks — probe generic candidates
    // plus the actual $HOME (only if set), instead of silently defaulting to one
    // operator's home directory.
    let mut out = Vec::new();
    for cand in ["/workspace", home.as_str()] {
        if !cand.is_empty() && Path::new(cand).is_dir() && !out.iter().any(|x| x == cand) {
            out.push(cand.to_string());
        }
    }
    if out.is_empty() {
        out.push("/workspace".to_string());
    }
    out
}

pub fn get_default_workspace() -> String {
    if let Ok(ws) = std::env::var("AGY_DEFAULT_WORKSPACE") {
        let t = ws.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    for cand in get_default_workspaces() {
        if Path::new(&cand).is_dir() {
            return cand;
        }
    }
    if Path::new("/workspace").is_dir() {
        "/workspace".to_string()
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/workspace".to_string())
    }
}

pub fn get_host_user() -> String {
    std::env::var("AGY_HOST_USER")
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub fn get_log_dir() -> PathBuf {
    let raw = std::env::var("AGY_LOG_DIR").unwrap_or_else(|_| "/var/log/agy".to_string());
    PathBuf::from(raw.trim())
}

pub fn get_scripts_dir() -> Option<PathBuf> {
    let raw = std::env::var("AGY_SCRIPTS_DIR").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

pub fn get_disk_paths() -> Vec<String> {
    let out = env_csv("AGY_DISK_PATHS");
    if out.is_empty() {
        vec!["/".to_string()]
    } else {
        out
    }
}

pub fn get_upload_dir() -> PathBuf {
    let raw = std::env::var("AGY_WEB_UPLOAD_DIR").unwrap_or_else(|_| "/data/uploads".to_string());
    PathBuf::from(raw.trim())
}

pub fn get_shared_files_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("AGY_WEB_SHARED_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let up = get_upload_dir();
    up.parent()
        .map(|p| p.join("shared"))
        .unwrap_or_else(|| PathBuf::from("/data/shared"))
}

pub fn get_share_max_bytes() -> usize {
    const DEFAULT_MAX: usize = 32 * 1024 * 1024;
    const HARD_MAX: usize = 100 * 1024 * 1024;
    std::env::var("AGY_SHARE_MAX_BYTES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1024, HARD_MAX))
        .unwrap_or(DEFAULT_MAX)
}

pub fn get_shared_max_age_secs() -> f64 {
    let days = std::env::var("AGY_SHARED_MAX_AGE_DAYS")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|d| *d >= 1.0 && *d <= 365.0)
        .unwrap_or(30.0);
    days * 86400.0
}

pub fn in_docker() -> bool {
    std::env::var("IN_DOCKER")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
}

pub(crate) fn which_exists(bin: &str) -> bool {
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.join(bin).is_file() {
                return true;
            }
        }
    }
    false
}

pub fn host_exec_available() -> bool {
    let mode = std::env::var("AGY_HOST_EXEC")
        .unwrap_or_else(|_| "auto".to_string())
        .trim()
        .to_lowercase();
    if matches!(mode.as_str(), "0" | "false" | "no" | "off" | "disabled") {
        return false;
    }
    if !in_docker() || !which_exists("nsenter") {
        return false;
    }
    if matches!(mode.as_str(), "1" | "true" | "yes" | "on" | "enabled") {
        return true;
    }
    let cache = HOST_EXEC_CACHE.get_or_init(|| Mutex::new(None));
    if let Some(v) = *lock_unpoison(cache) {
        return v;
    }
    let ok = Command::new("nsenter")
        .args([
            "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--", "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    *lock_unpoison(cache) = Some(ok);
    ok
}

pub fn rewrite_loopback_for_docker(url: &str) -> String {
    if !in_docker() || url.is_empty() {
        return url.to_string();
    }
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            if (host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]")
                && parsed.set_host(Some("host.docker.internal")).is_ok()
            {
                return parsed.to_string();
            }
        }
    }
    url.to_string()
}
