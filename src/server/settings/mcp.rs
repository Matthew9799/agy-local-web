//! LLM connection/profile settings, application configuration, Web Push, and MCP registry routes. Split from `settings.rs` (v5.20.0).

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::agent::get_gemini_api_key;
use crate::config::{
    get_default_workspace, get_default_workspaces, host_exec_available, invalidate_config_cache,
    load_config, provider_presets,
};
use crate::llama_slots;
use crate::mcp::{
    delete_server, get_scan_dirs, import_mcp_json_config, invalidate_mcp_discovery_cache,
    list_servers, save_servers, scan_directories, set_scan_dirs, upsert_server,
};
use crate::providers::get_provider_upstream;
use crate::push::{add_subscription, get_public_key, remove_subscription, send_push};
use crate::strata::{resolve_proxy_url, strata_base_url};
use crate::util::{env_truthy, validate_outbound_url_resolved};
use crate::AppState;
use super::redact::{redact_mcp_server, restore_masked_mcp_env, mcp_server_target_key, McpTargetKey};
use super::validate::{validate_mcp_server_url, validate_outbound_url};

use super::super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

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
    Json(mut body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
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
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let mut servers = list_servers(&st.db);
    let Some(pos) = servers.iter().position(|s| s["id"].as_str() == Some(&sid)) else {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    };
    let prev = servers[pos].clone();
    if let (Some(dst), Some(src)) = (servers[pos].as_object_mut(), body.as_object()) {
        for (k, v) in src {
            if k == "id" {
                continue;
            }
            dst.insert(k.clone(), v.clone());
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
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let auto_enable = body["auto_enable"].as_bool().unwrap_or(false);
    let parsed: Value = if let Some(txt) = body["json_text"].as_str() {
        serde_json::from_str::<Value>(txt)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, format!("Invalid JSON: {e}")))?
    } else {
        body.clone()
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
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let dirs: Vec<String> = body["dirs"]
        .as_array()
        .or_else(|| body["scan_dirs"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let updated = set_scan_dirs(&st.db, &dirs);
    Ok(Json(json!({"ok": true, "scan_dirs": updated})))
}

pub(in crate::server) async fn scan_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let db = st.db.clone();
    let out = tokio::task::spawn_blocking(move || scan_directories(&db, None, 3))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(out))
}
