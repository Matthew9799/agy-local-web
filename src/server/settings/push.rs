//! LLM connection/profile settings, application configuration, Web Push, and MCP registry routes. Split from `settings.rs` (v5.20.0).

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde_json::{json, Value};

use super::validate::validate_outbound_url;
use crate::push::{add_subscription, get_public_key, remove_subscription, send_push};
use crate::util::env_truthy;
use crate::AppState;

use super::super::common::{api_err, origin_host_from_headers, ApiErr, AuthSession, RequireRoot};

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
    Json(body): Json<crate::contracts::PatchAutoResumeReq>,
) -> Result<Json<Value>, ApiErr> {
    let enabled = body.enabled.unwrap_or(true);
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
    Json(body): Json<crate::contracts::PushSubscribeReq>,
) -> Result<Json<Value>, ApiErr> {
    let ep = body.endpoint.trim().to_string();
    let insecure_ok = env_truthy("AGY_ALLOW_INSECURE_PUSH");
    validate_outbound_url(&ep, !insecure_ok, !insecure_ok).await?;
    let raw_body = serde_json::to_value(&body)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let host = origin_host_from_headers(&headers);
    let subs = add_subscription(&st.db, &raw_body, ua, &host)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

pub(in crate::server) async fn push_unsubscribe_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<crate::contracts::PushUnsubscribeReq>,
) -> Result<Json<Value>, ApiErr> {
    let ep = body.endpoint.as_deref().unwrap_or("");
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
