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
use super::validate::validate_outbound_url;

use super::super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

pub(in crate::server) async fn get_auto_resume_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let enabled = st
        .db
        .get_setting("auto_resume_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    Ok(Json(json!({"enabled": enabled})))
}

pub(in crate::server) async fn patch_auto_resume_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let enabled = body["enabled"].as_bool().unwrap_or(true);
    st.db
        .set_setting("auto_resume_enabled", &json!(enabled))
        .map_err(|e| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save auto_resume_enabled: {e}"),
            )
        })?;
    Ok(Json(json!({"ok": true, "enabled": enabled})))
}

pub(in crate::server) async fn push_vapid_key_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let host = origin_host_from_headers(&headers);
    let pk = get_public_key(&st.db, &host);
    Ok(Json(json!({"public_key": pk})))
}

pub(in crate::server) async fn push_subscribe_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let ep = body["endpoint"].as_str().unwrap_or("").trim();
    let insecure_ok = env_truthy("AGY_ALLOW_INSECURE_PUSH");
    validate_outbound_url(ep, !insecure_ok, !insecure_ok).await?;
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let host = origin_host_from_headers(&headers);
    let subs = add_subscription(&st.db, &body, ua, &host)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

pub(in crate::server) async fn push_unsubscribe_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let ep = body["endpoint"].as_str().unwrap_or("");
    let subs = remove_subscription(&st.db, ep);
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

pub(in crate::server) async fn push_test_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let host = origin_host_from_headers(&headers);
    let res = send_push(
        &st.db,
        &st.http,
        "Antigravity Push Test",
        "Push notifications are active and working!",
        "/",
        "test",
        &host,
    )
    .await;
    Ok(Json(res))
}
