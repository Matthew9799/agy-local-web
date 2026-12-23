//! Workspace file list/read/write routes and path confinement. Split 1:1 from `workspace.rs` (v5.22.0).

use std::io::Read;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::{get_default_workspace, get_default_workspaces};
use crate::db::Database;
use crate::tools::canonicalize_partial_strict;
use crate::util::env_truthy;
use crate::AppState;

use super::super::common::{api_err, ApiErr, RequireRoot};

#[derive(Deserialize)]
pub(super) struct PathQuery {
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

pub(super) fn files_confine(db: &Database, raw: &str, for_write: bool) -> Result<PathBuf, ApiErr> {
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

pub(super) async fn list_files_handler(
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

pub(super) async fn read_file_handler(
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

pub(super) async fn write_file_handler(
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
