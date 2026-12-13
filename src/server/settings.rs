//! LLM connection/profile settings, application configuration, Web Push, and MCP registry routes.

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
use crate::mcp::{
    delete_server, get_scan_dirs, import_mcp_json_config, invalidate_mcp_discovery_cache,
    list_servers, save_servers, scan_directories, set_scan_dirs, set_server_enabled, upsert_server,
};
use crate::providers::{get_provider_upstream, list_provider_models};
use crate::push::{add_subscription, get_public_key, remove_subscription, send_push};
use crate::strata::{resolve_proxy_url, strata_base_url};
use crate::AppState;

use super::common::{api_err, json_extra_headers, origin_host_from_headers, ApiErr, AuthSession};

const MASKED_SECRET: &str = "••••";

const MUTABLE_SETTINGS_KEYS: &[&str] = &[
    "idle_unload_minutes",
    "gemini_api_key",
    "auto_resume_enabled",
    "subagents_enabled",
    "native_subagents_enabled",
    "subagents_orchestrator_only",
    "subagents_max_parallel",
    "default_workspace",
    "mcp_scan_dirs",
    "compaction_token_threshold",
    "theme",
    "push_enabled",
    "extra_file_roots",
];

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/settings/connection", get(get_connection_handler).put(put_connection_handler))
        .route("/api/settings/connection/test", post(test_connection_handler))
        .route("/api/settings/profiles", get(list_profiles_handler).post(save_profile_handler))
        .route("/api/settings/profiles/:pid/activate", post(activate_profile_handler))
        .route("/api/settings/profiles/:pid", delete(delete_profile_handler))
        .route("/api/config", get(get_config_handler))
        .route("/api/settings", get(get_settings_handler).patch(patch_settings_handler))
        .route("/api/settings/auto-resume", get(get_auto_resume_handler).patch(patch_auto_resume_handler))
        .route("/api/push/vapid-public-key", get(push_vapid_key_handler))
        .route("/api/push/subscribe", post(push_subscribe_handler))
        .route("/api/push/unsubscribe", post(push_unsubscribe_handler))
        .route("/api/push/test", post(push_test_handler))
        .route("/api/mcp/servers", get(list_mcp_handler).post(add_mcp_handler))
        .route("/api/mcp/servers/:sid", patch(patch_mcp_handler).delete(delete_mcp_handler))
        .route("/api/mcp/import-json", post(import_mcp_handler))
        .route("/api/mcp/scan-dirs", put(set_mcp_scan_dirs_handler))
        .route("/api/mcp/scan", post(scan_mcp_handler))
}

fn redact_extra_headers(hdrs: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = hdrs.as_object() {
        for (k, v) in obj {
            let low = k.to_ascii_lowercase();
            let sensitive = ["auth", "key", "token", "secret", "cookie", "pass"]
                .iter()
                .any(|p| low.contains(p));
            out.insert(
                k.clone(),
                json!(if sensitive {
                    "***".to_string()
                } else {
                    v.as_str().unwrap_or("").to_string()
                }),
            );
        }
    }
    Value::Object(out)
}

pub(crate) fn redact_connection_secrets(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    let top_has = obj
        .get("api_key")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if top_has {
        obj.insert("api_key".to_string(), json!(MASKED_SECRET));
    }
    let nested_has = if let Some(conn) = obj.get_mut("connection") {
        redact_connection_secrets(conn);
        conn.get("has_api_key").and_then(|v| v.as_bool()).unwrap_or(false)
    } else {
        false
    };
    obj.insert("has_api_key".to_string(), json!(top_has || nested_has));
}

pub(crate) fn redact_profile(mut prof: Value) -> Value {
    redact_connection_secrets(&mut prof);
    prof
}

pub(crate) fn validate_mutable_settings_keys(
    obj: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    for k in obj.keys() {
        if !MUTABLE_SETTINGS_KEYS.contains(&k.as_str()) {
            return Err(format!("Setting '{k}' cannot be modified via /api/settings"));
        }
    }
    Ok(())
}

fn build_connection_view(cfg: &Value) -> Value {
    let up = get_provider_upstream(cfg);
    json!({
        "type": up["type"],
        "label": up["label"],
        "base_url": up["base_url"],
        "has_api_key": !up["api_key"].as_str().unwrap_or("").is_empty(),
        "model": up["model"],
        "extra_headers": redact_extra_headers(&up["extra_headers"]),
        "compaction_token_threshold": cfg["agent"]["compaction_token_threshold"].as_i64().unwrap_or(96000),
        "strata_host": cfg["desktop"]["host"].as_str().unwrap_or("host.docker.internal"),
        "strata_port": cfg["desktop"]["port"].as_u64().unwrap_or(1234),
        "strata_mac": cfg["desktop"]["mac"].as_str().unwrap_or(""),
        "wol_enabled": cfg["desktop"]["wol_enabled"].as_bool().unwrap_or(false),
        "wol_broadcasts": cfg["desktop"]["wol_broadcasts"],
        "proxy_mode": cfg["proxy"]["mode"].as_str().unwrap_or("direct"),
        "lms2_proxy_url": cfg["proxy"]["lms2_proxy_url"].as_str().unwrap_or(""),
        "lms_proxy_url": cfg["proxy"]["lms_proxy_url"].as_str().unwrap_or(""),
    })
}

async fn get_connection_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config(&st.db);
    let saved = st.db.get_setting("llm_connection").map(|mut s| {
        redact_connection_secrets(&mut s);
        s
    });
    Ok(Json(json!({
        "connection": build_connection_view(&cfg),
        "presets": provider_presets(),
        "saved": saved,
        "gemini_api_key_set": !get_gemini_api_key(&st.db).is_empty(),
    })))
}

async fn put_connection_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let mut obj = body.as_object().cloned().unwrap_or_default();
    let clear_key = obj.remove("clear_api_key").and_then(|v| v.as_bool()).unwrap_or(false);
    if clear_key {
        obj.insert("api_key".to_string(), json!(""));
    } else if obj.get("api_key").and_then(|v| v.as_str()) == Some(MASKED_SECRET)
        || obj.get("api_key").map(|v| v.is_null()).unwrap_or(false)
    {
        if let Some(prev) = st.db.get_setting("llm_connection") {
            obj.insert("api_key".to_string(), prev["api_key"].clone());
        } else {
            obj.remove("api_key");
        }
    }
    let val = Value::Object(obj);
    let _ = st.db.set_setting("llm_connection", &val);
    if val["type"].as_str() == Some("gemini") {
        if let Some(k) = val["api_key"].as_str() {
            if !k.is_empty() {
                let _ = st.db.set_setting("gemini_api_key", &json!(k));
            }
        }
    }
    invalidate_config_cache();
    let cfg = load_config(&st.db);
    let up = get_provider_upstream(&cfg);
    let extra_hdrs = json_extra_headers(&up["extra_headers"]);
    let models = list_provider_models(
        &st.http,
        up["type"].as_str().unwrap_or(""),
        up["base_url"].as_str().unwrap_or(""),
        up["api_key"].as_str().unwrap_or(""),
        &extra_hdrs,
        5.0,
    )
    .await;
    Ok(Json(json!({
        "ok": true,
        "connection": build_connection_view(&cfg),
        "models": models,
    })))
}

async fn test_connection_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let mut cfg = load_config(&st.db);
    if let Some(obj) = body.as_object() {
        if let Some(prov) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
            for (k, v) in obj {
                prov.insert(k.clone(), v.clone());
            }
        }
    }
    let up = get_provider_upstream(&cfg);
    let extra_hdrs = json_extra_headers(&up["extra_headers"]);
    let res = list_provider_models(
        &st.http,
        up["type"].as_str().unwrap_or(""),
        up["base_url"].as_str().unwrap_or(""),
        up["api_key"].as_str().unwrap_or(""),
        &extra_hdrs,
        5.0,
    )
    .await;
    Ok(Json(res))
}

async fn list_profiles_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let profiles: Vec<Value> = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(redact_profile)
        .collect();
    Ok(Json(json!({"profiles": profiles})))
}

async fn save_profile_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(mut body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let name = body["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Profile name is required"));
    }
    let mut profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let pid = body["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..10].to_string());

    let existing_prof = profiles.iter().find(|p| p["id"].as_str() == Some(&pid)).cloned();
    let stored_conn = st.db.get_setting("llm_connection");
    let restore_key = |field_key: Option<&str>, nested: bool| -> Option<Value> {
        if field_key == Some(MASKED_SECRET) {
            if let Some(ref ep) = existing_prof {
                let k = if nested { &ep["connection"]["api_key"] } else { &ep["api_key"] };
                if k.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                    return Some(k.clone());
                }
            }
            if let Some(ref sc) = stored_conn {
                if sc["api_key"].as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                    return Some(sc["api_key"].clone());
                }
            }
        }
        None
    };

    let top_restored = restore_key(body.get("api_key").and_then(|v| v.as_str()), false);
    let nested_restored = restore_key(
        body.get("connection")
            .and_then(|c| c.get("api_key"))
            .and_then(|v| v.as_str()),
        true,
    );

    if let Some(o) = body.as_object_mut() {
        o.insert("id".to_string(), json!(pid));
        o.insert("name".to_string(), json!(name));
        if let Some(k) = top_restored {
            o.insert("api_key".to_string(), k);
        }
        if let Some(k) = nested_restored {
            if let Some(conn_obj) = o.get_mut("connection").and_then(|v| v.as_object_mut()) {
                conn_obj.insert("api_key".to_string(), k);
            }
        }
    }
    if let Some(pos) = profiles.iter().position(|p| p["id"].as_str() == Some(&pid)) {
        profiles[pos] = body.clone();
    } else {
        profiles.push(body.clone());
    }
    let _ = st.db.set_setting("llm_profiles", &json!(profiles));
    let safe_profile = redact_profile(body);
    let safe_profiles: Vec<Value> = profiles.into_iter().map(redact_profile).collect();
    Ok(Json(json!({"ok": true, "profile": safe_profile, "profiles": safe_profiles})))
}

async fn activate_profile_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let Some(prof) = profiles.into_iter().find(|p| p["id"].as_str() == Some(&pid)) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Profile not found"));
    };
    let conn = prof.get("connection").cloned().unwrap_or_else(|| prof.clone());
    let _ = st.db.set_setting("llm_connection", &conn);
    invalidate_config_cache();
    let cfg = load_config(&st.db);
    Ok(Json(json!({"ok": true, "connection": build_connection_view(&cfg)})))
}

async fn delete_profile_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let mut profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let before = profiles.len();
    profiles.retain(|p| p["id"].as_str() != Some(&pid));
    if profiles.len() == before {
        return Err(api_err(StatusCode::NOT_FOUND, "Profile not found"));
    }
    let _ = st.db.set_setting("llm_profiles", &json!(profiles));
    let safe_profiles: Vec<Value> = profiles.into_iter().map(redact_profile).collect();
    Ok(Json(json!({"ok": true, "profiles": safe_profiles})))
}

async fn get_config_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let mut cfg = load_config(&st.db);
    let conn_view = build_connection_view(&cfg);
    if let Some(s) = cfg.get_mut("strata") {
        redact_connection_secrets(s);
    }
    if let Some(p) = cfg.get_mut("provider") {
        redact_connection_secrets(p);
    }
    let mut workspaces: Vec<String> = get_default_workspaces()
        .into_iter()
        .filter(|w| std::path::Path::new(w).exists())
        .collect();
    if workspaces.is_empty() {
        workspaces.push(get_default_workspace());
    }
    let profiles: Vec<Value> = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(redact_profile)
        .collect();
    let has_saved_conn = st
        .db
        .get_setting("llm_connection")
        .and_then(|v| v.as_object().map(|o| !o.is_empty()))
        .unwrap_or(false);
    let has_env_conn = ["LLM_BASE_URL", "AGY_LOCAL_CONFIG", "STRATA_HOST", "GEMINI_API_KEY"]
        .iter()
        .any(|k| !std::env::var(k).unwrap_or_default().is_empty());
    let presets = provider_presets();
    let strata_url = strata_base_url(&cfg);
    let proxy_info = resolve_proxy_url(&cfg, None).await.ok();
    let idle_unload = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_i64())
        .unwrap_or(30);
    Ok(Json(json!({
        "config": cfg,
        "connection": conn_view,
        "profiles": profiles,
        "needs_setup": !(has_saved_conn || has_env_conn),
        "presets": presets,
        "workspaces": workspaces,
        "default_workspace": get_default_workspace(),
        "host_exec": host_exec_available(),
        "mcp_servers": list_servers(&st.db),
        "personas": st.db.list_personas(),
        "templates": st.db.list_templates(),
        "idle_unload_minutes": idle_unload,
        "gemini_configured": !get_gemini_api_key(&st.db).is_empty(),
        "strata_url": strata_url,
        "proxy": proxy_info,
    })))
}

async fn get_settings_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({
        "idle_unload_minutes": st.db.get_setting("idle_unload_minutes").unwrap_or(json!(30)),
        "auto_resume_enabled": st.db.get_setting("auto_resume_enabled").unwrap_or(json!(true)),
        "gemini_api_key_set": !get_gemini_api_key(&st.db).is_empty(),
        "subagents_enabled": st.manager.subagents_enabled(),
        "native_subagents_enabled": st.manager.native_subagents_enabled(),
        "subagents_max_parallel": st.manager.subagents_max_parallel(),
    })))
}

async fn patch_settings_handler(
    auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    if let Some(obj) = body.as_object() {
        validate_mutable_settings_keys(obj).map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
        for (k, v) in obj {
            let _ = st.db.set_setting(k, v);
        }
        invalidate_config_cache();
    }
    get_settings_handler(auth, State(st)).await
}

async fn get_auto_resume_handler(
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

async fn patch_auto_resume_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let enabled = body["enabled"].as_bool().unwrap_or(true);
    let _ = st.db.set_setting("auto_resume_enabled", &json!(enabled));
    Ok(Json(json!({"ok": true, "enabled": enabled})))
}

async fn push_vapid_key_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let host = origin_host_from_headers(&headers);
    let pk = get_public_key(&st.db, &host);
    Ok(Json(json!({"public_key": pk})))
}

async fn push_subscribe_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    let host = origin_host_from_headers(&headers);
    let subs = add_subscription(&st.db, &body, ua, &host)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

async fn push_unsubscribe_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let ep = body["endpoint"].as_str().unwrap_or("");
    let subs = remove_subscription(&st.db, ep);
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

async fn push_test_handler(
    _auth: AuthSession,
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

async fn list_mcp_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({
        "servers": list_servers(&st.db),
        "scan_dirs": get_scan_dirs(&st.db),
    })))
}

async fn add_mcp_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let srv = upsert_server(&st.db, &body);
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "server": srv, "servers": list_servers(&st.db)})))
}

async fn patch_mcp_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    if let Some(enabled) = body["enabled"].as_bool() {
        if let Some(srv) = set_server_enabled(&st.db, &sid, enabled) {
            invalidate_mcp_discovery_cache();
            return Ok(Json(json!({"ok": true, "server": srv, "servers": list_servers(&st.db)})));
        }
    }
    let mut servers = list_servers(&st.db);
    let Some(pos) = servers.iter().position(|s| s["id"].as_str() == Some(&sid)) else {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    };
    if let (Some(dst), Some(src)) = (servers[pos].as_object_mut(), body.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let updated = servers[pos].clone();
    let saved = save_servers(&st.db, &servers);
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "server": updated, "servers": saved})))
}

async fn delete_mcp_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !delete_server(&st.db, &sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    }
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "servers": list_servers(&st.db)})))
}

async fn import_mcp_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let auto_enable = body["auto_enable"].as_bool().unwrap_or(true);
    let parsed: Value = if let Some(txt) = body["json_text"].as_str() {
        serde_json::from_str::<Value>(txt)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, format!("Invalid JSON: {e}")))?
    } else {
        body.clone()
    };
    let imported = import_mcp_json_config(&parsed, "manual_import", auto_enable);
    for srv in &imported {
        upsert_server(&st.db, srv);
    }
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "imported": imported, "imported_count": imported.len(), "servers": list_servers(&st.db)})))
}

async fn set_mcp_scan_dirs_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let dirs: Vec<String> = body["dirs"]
        .as_array()
        .or_else(|| body["scan_dirs"].as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let updated = set_scan_dirs(&st.db, &dirs);
    Ok(Json(json!({"ok": true, "scan_dirs": updated})))
}

async fn scan_mcp_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(scan_directories(&st.db, None, 3)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{redact_connection_secrets, redact_profile, validate_mutable_settings_keys};

    #[test]
    fn mutable_settings_allowlist_blocks_internal_keys() {
        let mut ok_map = serde_json::Map::new();
        ok_map.insert("idle_unload_minutes".into(), json!(15));
        assert!(validate_mutable_settings_keys(&ok_map).is_ok());

        let mut bad_map = serde_json::Map::new();
        bad_map.insert("auth_password_hash".into(), json!("evil"));
        assert!(validate_mutable_settings_keys(&bad_map).is_err());

        let mut bad_tx = serde_json::Map::new();
        bad_tx.insert("live_transcript:c1".into(), json!([]));
        assert!(validate_mutable_settings_keys(&bad_tx).is_err());
    }

    #[test]
    fn redacts_top_level_and_nested_profile_keys() {
        let redacted = redact_profile(json!({
            "id": "p1",
            "name": "Secret Profile",
            "api_key": "sk-top-secret",
            "connection": {"type": "openai", "api_key": "sk-nested-secret"}
        }));
        assert_eq!(redacted["api_key"], "••••");
        assert_eq!(redacted["connection"]["api_key"], "••••");
        assert_eq!(redacted["has_api_key"], true);
        assert_eq!(redacted["connection"]["has_api_key"], true);

        let mut empty_conn = json!({"type": "ollama"});
        redact_connection_secrets(&mut empty_conn);
        assert_eq!(empty_conn["has_api_key"], false);
        assert!(empty_conn.get("api_key").is_none());
    }
}

