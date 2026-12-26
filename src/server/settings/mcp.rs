//! LLM connection/profile settings, application configuration, Web Push, and MCP registry routes. Split from `settings.rs` (v5.20.0).

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

use super::redact::{redact_mcp_server, restore_masked_mcp_env};
use super::validate::validate_mcp_server_url;
use crate::mcp::{
    delete_server, get_scan_dirs, import_mcp_json_config, invalidate_mcp_discovery_cache,
    list_servers, save_servers, scan_directories, set_scan_dirs, upsert_server,
};
use crate::AppState;

use super::super::common::{api_err, ApiErr, RequireRoot};

pub(in crate::server) async fn list_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let servers: Vec<Value> = list_servers(&st.db)
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Ok(Json(json!({
        "servers": servers,
        "scan_dirs": get_scan_dirs(&st.db),
    })))
}

pub(in crate::server) async fn add_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<crate::contracts::McpServerUpsertReq>,
) -> Result<Json<Value>, ApiErr> {
    let mut body = serde_json::to_value(&body)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    validate_mcp_server_url(&body).await?;
    if let Some(sid) = body["id"].as_str().map(str::to_string) {
        let prev = list_servers(&st.db)
            .into_iter()
            .find(|s| s["id"].as_str() == Some(&sid));
        restore_masked_mcp_env(&mut body, prev.as_ref());
    }
    let srv = redact_mcp_server(upsert_server(&st.db, &body));
    invalidate_mcp_discovery_cache();
    let servers: Vec<Value> = list_servers(&st.db)
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Ok(Json(json!({"ok": true, "server": srv, "servers": servers})))
}

pub(in crate::server) async fn patch_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
    Json(body): Json<crate::contracts::McpServerUpsertReq>,
) -> Result<Json<Value>, ApiErr> {
    let body = serde_json::to_value(&body)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut servers = list_servers(&st.db);
    let Some(pos) = servers.iter().position(|s| s["id"].as_str() == Some(&sid)) else {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    };
    let prev = servers[pos].clone();
    let prev_target = super::redact::mcp_server_target_key(&prev);
    let mut explicitly_set_env = false;
    let mut explicitly_set_headers = false;
    if let (Some(dst), Some(src)) = (servers[pos].as_object_mut(), body.as_object()) {
        for (k, v) in src {
            if k == "id" || v.is_null() {
                continue;
            }
            if k == "env" {
                explicitly_set_env = true;
            }
            if k == "headers" {
                explicitly_set_headers = true;
            }
            dst.insert(k.clone(), v.clone());
        }
    }
    let same_target = super::redact::mcp_server_target_key(&servers[pos]) == prev_target;
    if !same_target {
        if !explicitly_set_env {
            if let Some(dst) = servers[pos].as_object_mut() {
                dst.insert("env".to_string(), json!({}));
            }
        }
        if !explicitly_set_headers {
            if let Some(dst) = servers[pos].as_object_mut() {
                dst.remove("headers");
            }
        }
    }
    restore_masked_mcp_env(&mut servers[pos], Some(&prev));
    validate_mcp_server_url(&servers[pos]).await?;
    let saved = save_servers(&st.db, &servers);
    let updated = saved
        .iter()
        .find(|s| s["id"].as_str() == Some(&sid))
        .cloned()
        .unwrap_or_else(|| servers[pos].clone());
    invalidate_mcp_discovery_cache();
    let safe_servers: Vec<Value> = saved.into_iter().map(redact_mcp_server).collect();
    Ok(Json(
        json!({"ok": true, "server": redact_mcp_server(updated), "servers": safe_servers}),
    ))
}

pub(in crate::server) async fn delete_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !delete_server(&st.db, &sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    }
    invalidate_mcp_discovery_cache();
    let servers: Vec<Value> = list_servers(&st.db)
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Ok(Json(json!({"ok": true, "servers": servers})))
}

pub(in crate::server) async fn import_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<crate::contracts::McpImportReq>,
) -> Result<Json<Value>, ApiErr> {
    let auto_enable = body.auto_enable.unwrap_or(false);
    let parsed: Value = if let Some(ref txt) = body.json_text {
        serde_json::from_str::<Value>(txt)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, format!("Invalid JSON: {e}")))?
    } else {
        Value::Object(body.extra)
    };
    let imported = import_mcp_json_config(&parsed, "manual_import", auto_enable);
    for srv in &imported {
        validate_mcp_server_url(srv).await?;
    }
    for srv in &imported {
        upsert_server(&st.db, srv);
    }
    invalidate_mcp_discovery_cache();
    let safe_imported: Vec<Value> = imported.into_iter().map(redact_mcp_server).collect();
    let servers: Vec<Value> = list_servers(&st.db)
        .into_iter()
        .map(redact_mcp_server)
        .collect();
    Ok(Json(json!({
        "ok": true,
        "imported": safe_imported,
        "imported_count": safe_imported.len(),
        "servers": servers,
    })))
}

pub(in crate::server) async fn set_mcp_scan_dirs_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<crate::contracts::McpScanDirsReq>,
) -> Result<Json<Value>, ApiErr> {
    let dirs: Vec<String> = body.dirs.or(body.scan_dirs).unwrap_or_default();
    let updated = set_scan_dirs(&st.db, &dirs);
    Ok(Json(json!({"ok": true, "scan_dirs": updated})))
}

pub(in crate::server) async fn scan_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let db = st.db.clone();
    let mut out = tokio::task::spawn_blocking(move || scan_directories(&db, None, 3))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    for key in ["added", "servers"] {
        if let Some(arr) = out.get_mut(key).and_then(|v| v.as_array_mut()) {
            for srv in arr.iter_mut() {
                let raw = std::mem::take(srv);
                *srv = redact_mcp_server(raw);
            }
        }
    }
    Ok(Json(out))
}
