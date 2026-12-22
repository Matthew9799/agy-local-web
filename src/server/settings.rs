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

use super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

const MASKED_SECRET: &str = "••••";

const MUTABLE_SETTINGS_KEYS: &[&str] = &[
    "idle_unload_minutes",
    "gemini_api_key",
    "auto_resume_enabled",
    "llama_slot_caching",
    "llama_golden_prefill",
    "llama_golden_blocking",
    "llama_cram_mib",
    "mandatory_notes_enabled",
    "subagents_enabled",
    "native_subagents_enabled",
    "subagents_orchestrator_only",
    "subagents_max_parallel",
    "default_workspace",
    "mcp_scan_dirs",
    "compaction_token_threshold",
    "theme",
    "push_enabled",
];

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/settings/connection",
            get(get_connection_handler).put(put_connection_handler),
        )
        .route(
            "/api/settings/connection/test",
            post(test_connection_handler),
        )
        .route(
            "/api/settings/profiles",
            get(list_profiles_handler).post(save_profile_handler),
        )
        .route(
            "/api/settings/profiles/:pid/activate",
            post(activate_profile_handler),
        )
        .route(
            "/api/settings/profiles/:pid",
            delete(delete_profile_handler),
        )
        .route("/api/config", get(get_config_handler))
        .route("/api/llama-slots/status", get(llama_slots_status_handler))
        .route("/api/llama-slots/bake", post(llama_slots_bake_handler))
        .route("/api/llama-slots/ensure", post(llama_slots_ensure_handler))
        .route(
            "/api/settings",
            get(get_settings_handler).patch(patch_settings_handler),
        )
        .route(
            "/api/settings/auto-resume",
            get(get_auto_resume_handler).patch(patch_auto_resume_handler),
        )
        .route("/api/push/vapid-public-key", get(push_vapid_key_handler))
        .route("/api/push/subscribe", post(push_subscribe_handler))
        .route("/api/push/unsubscribe", post(push_unsubscribe_handler))
        .route("/api/push/test", post(push_test_handler))
        .route(
            "/api/mcp/servers",
            get(list_mcp_handler).post(add_mcp_handler),
        )
        .route(
            "/api/mcp/servers/:sid",
            patch(patch_mcp_handler).delete(delete_mcp_handler),
        )
        .route("/api/mcp/import-json", post(import_mcp_handler))
        .route("/api/mcp/scan-dirs", put(set_mcp_scan_dirs_handler))
        .route("/api/mcp/scan", post(scan_mcp_handler))
}

fn is_sensitive_header_name(k: &str) -> bool {
    let low = k.to_ascii_lowercase();
    [
        "auth", "key", "token", "secret", "cookie", "pass", "pwd", "bearer", "jwt", "session",
        "cred", "sig", "private",
    ]
    .iter()
    .any(|p| low.contains(p))
}

fn redact_extra_headers(hdrs: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = hdrs.as_object() {
        for (k, v) in obj {
            out.insert(
                k.clone(),
                json!(if is_sensitive_header_name(k) {
                    "***".to_string()
                } else {
                    v.as_str().unwrap_or("").to_string()
                }),
            );
        }
    }
    Value::Object(out)
}

fn redact_mcp_server(mut srv: Value) -> Value {
    if let Some(env_obj) = srv.get_mut("env").and_then(|v| v.as_object_mut()) {
        for (k, v) in env_obj.iter_mut() {
            if is_sensitive_header_name(k) && !v.as_str().unwrap_or("").is_empty() {
                *v = json!(MASKED_SECRET);
            }
        }
    }
    if let Some(hdr_obj) = srv.get_mut("headers").and_then(|v| v.as_object_mut()) {
        for (k, v) in hdr_obj.iter_mut() {
            if is_sensitive_header_name(k) && !v.as_str().unwrap_or("").is_empty() {
                *v = json!(MASKED_SECRET);
            }
        }
    }
    srv
}

#[derive(PartialEq, Eq)]
struct McpTargetKey {
    transport: String,
    command: String,
    args: Vec<String>,
    url_origin: Option<(String, String, u16)>,
}

fn mcp_server_target_key(srv: &Value) -> McpTargetKey {
    let transport = srv["transport"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let command = srv["command"].as_str().unwrap_or("").trim().to_string();
    let args: Vec<String> = srv["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let url_origin = srv["url"].as_str().and_then(url_origin);
    McpTargetKey {
        transport,
        command,
        args,
        url_origin,
    }
}

fn restore_masked_mcp_env(srv: &mut Value, prev: Option<&Value>) {
    let Some(prev_val) = prev else {
        return;
    };
    let same_target = mcp_server_target_key(srv) == mcp_server_target_key(prev_val);
    let prev_env = prev_val.get("env").and_then(|v| v.as_object());
    if let Some(env_obj) = srv.get_mut("env").and_then(|v| v.as_object_mut()) {
        for (k, v) in env_obj.iter_mut() {
            if matches!(v.as_str(), Some(MASKED_SECRET | "***")) {
                if same_target {
                    if let Some(orig) = prev_env.and_then(|p| p.get(k)) {
                        *v = orig.clone();
                        continue;
                    }
                }
                *v = json!("");
            }
        }
    }
}

async fn validate_outbound_url(
    raw: &str,
    require_https: bool,
    block_private: bool,
) -> Result<(), ApiErr> {
    validate_outbound_url_resolved(raw, require_https, block_private)
        .await
        .map(|_| ())
        .map_err(|msg| api_err(StatusCode::BAD_REQUEST, msg))
}

async fn validate_strata_host(host: &str) -> Result<(), ApiErr> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains("://")
        || trimmed.contains('/')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('@')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid strata_host"));
    }
    let probe = if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("http://[{trimmed}]/")
    } else {
        format!("http://{trimmed}/")
    };
    validate_outbound_url(&probe, false, false).await
}

fn validate_setting_value(key: &str, val: &Value) -> Result<(), String> {
    match key {
        "idle_unload_minutes" => {
            let n = val
                .as_f64()
                .ok_or_else(|| "idle_unload_minutes must be a number".to_string())?;
            if !n.is_finite() || !(0.0..=10_080.0).contains(&n) {
                return Err("idle_unload_minutes must be between 0 and 10080".to_string());
            }
        }
        "compaction_token_threshold" => {
            let n = val
                .as_i64()
                .ok_or_else(|| "compaction_token_threshold must be an integer".to_string())?;
            if !(1_000..=10_000_000).contains(&n) {
                return Err("compaction_token_threshold out of range".to_string());
            }
        }
        "llama_cram_mib" => {
            let n = val
                .as_i64()
                .ok_or_else(|| "llama_cram_mib must be an integer".to_string())?;
            if !(0..=1_048_576).contains(&n) {
                return Err("llama_cram_mib out of range".to_string());
            }
        }
        "subagents_max_parallel" => {
            let n = val
                .as_i64()
                .ok_or_else(|| "subagents_max_parallel must be an integer".to_string())?;
            if !(0..=32).contains(&n) {
                return Err("subagents_max_parallel must be between 0 and 32".to_string());
            }
        }
        "auto_resume_enabled"
        | "llama_slot_caching"
        | "llama_golden_prefill"
        | "llama_golden_blocking"
        | "mandatory_notes_enabled"
        | "subagents_enabled"
        | "native_subagents_enabled"
        | "subagents_orchestrator_only"
        | "push_enabled" => {
            if !val.is_boolean() {
                return Err(format!("{key} must be a boolean"));
            }
        }
        "gemini_api_key" | "default_workspace" | "theme" => {
            if !val.is_string() {
                return Err(format!("{key} must be a string"));
            }
        }
        "mcp_scan_dirs" => {
            let arr = val
                .as_array()
                .ok_or_else(|| format!("{key} must be an array of strings"))?;
            if !arr.iter().all(|v| v.is_string()) {
                return Err(format!("{key} must contain only strings"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn url_origin(raw: &str) -> Option<(String, String, u16)> {
    let u = reqwest::Url::parse(raw.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let port = u.port_or_known_default()?;
    Some((u.scheme().to_ascii_lowercase(), host, port))
}

fn format_origin_tuple(scheme: &str, host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

fn effective_connection_origin(
    ptype: &str,
    base_url: &str,
    strata_host: &str,
    strata_port: u64,
) -> Option<String> {
    let ptype = ptype.trim().to_ascii_lowercase();
    if ptype == "gemini" {
        return Some("https://generativelanguage.googleapis.com:443".to_string());
    }
    if ptype == "strata" {
        let base_trimmed = base_url.trim();
        let scheme = if !base_trimmed.is_empty() {
            url_origin(base_trimmed)
                .map(|(s, _, _)| s)
                .unwrap_or_else(|| "http".to_string())
        } else {
            "http".to_string()
        };
        let host = strata_host.trim();
        if !host.is_empty() {
            let port = if strata_port > 0 && strata_port <= u16::MAX as u64 {
                strata_port as u16
            } else {
                1234
            };
            let probe = if host.contains(':') && !host.starts_with('[') {
                format!("{scheme}://[{host}]:{port}/")
            } else {
                format!("{scheme}://{host}:{port}/")
            };
            return url_origin(&probe).map(|(s, h, p)| format_origin_tuple(&s, &h, p));
        }
        return url_origin(base_trimmed).map(|(s, h, p)| format_origin_tuple(&s, &h, p));
    }
    url_origin(base_url).map(|(s, h, p)| format_origin_tuple(&s, &h, p))
}

fn proxy_url_origin_unchanged(candidate_opt: Option<&str>, prev_opt: Option<&str>) -> bool {
    match (
        candidate_opt.map(str::trim).filter(|s| !s.is_empty()),
        prev_opt.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (None, None) => true,
        (Some(c), Some(p)) => url_origin(c).is_some() && url_origin(c) == url_origin(p),
        (None, Some(_)) | (Some(_), None) => false,
    }
}

async fn validate_mcp_server_url(srv: &Value) -> Result<(), ApiErr> {
    if let Some(u) = srv.get("url").and_then(|v| v.as_str()).map(str::trim) {
        if !u.is_empty() {
            validate_outbound_url(u, false, false).await?;
        }
    }
    Ok(())
}

fn restore_masked_headers(new_val: &mut Value, prev_headers: &Value, same_origin: bool) {
    let Some(obj) = new_val.as_object_mut() else {
        return;
    };
    let prev_obj = prev_headers.as_object();
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        let is_masked = matches!(
            obj.get(&k).and_then(|v| v.as_str()),
            Some("***" | MASKED_SECRET)
        );
        if is_masked {
            if same_origin {
                if let Some(orig) = prev_obj.and_then(|p| p.get(&k)) {
                    obj.insert(k, orig.clone());
                    continue;
                }
            }
            obj.remove(&k);
        }
    }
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
    if let Some(eh) = obj.get("extra_headers").filter(|v| v.is_object()) {
        let red = redact_extra_headers(eh);
        obj.insert("extra_headers".to_string(), red);
    }
    let nested_has = if let Some(conn) = obj.get_mut("connection") {
        redact_connection_secrets(conn);
        conn.get("has_api_key")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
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
            return Err(format!(
                "Setting '{k}' cannot be modified via /api/settings"
            ));
        }
    }
    Ok(())
}

/// Public wrapper so integration tests can assert the PATCH allowlist
/// accepts the v5.9.0 slot-caching / mandatory-notes keys without standing
/// up a full server.
pub fn validate_mutable_settings_keys_for_test(
    obj: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    validate_mutable_settings_keys(obj)
}

fn build_connection_view(cfg: &Value) -> Value {
    let up = get_provider_upstream(cfg);
    json!({
        "type": up["type"],
        "label": up["label"],
        "base_url": up["base_url"],
        "has_api_key": crate::strata::effective_api_key(up["api_key"].as_str().unwrap_or("")).is_some(),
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
    _auth: RequireRoot,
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
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let mut obj = body.as_object().cloned().unwrap_or_default();
    // A save must always self-identify its provider type. The UI always sends
    // `type` from #conn-type, but a missing/blank type used to fall through
    // to the env/legacy layer's strata assertion on the next load — the
    // reported "keeps reverting to Strata" bug. Normalise here (and in
    // apply_db_layer) so the stored payload can never be typeless.
    let raw_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    if raw_type.is_none() {
        obj.insert("type".to_string(), json!("llama_cpp"));
    }
    let new_base = obj
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !new_base.is_empty() {
        validate_outbound_url(&new_base, false, false).await?;
    }
    for key in ["lms2_proxy_url", "lms_proxy_url"] {
        if let Some(u) = obj.get(key).and_then(|v| v.as_str()).map(str::trim) {
            if !u.is_empty() {
                validate_outbound_url(u, false, false).await?;
            }
        }
    }
    if let Some(sh) = obj.get("strata_host").and_then(|v| v.as_str()) {
        validate_strata_host(sh).await?;
    }
    let prev_cfg = load_config(&st.db);
    let prev_up = get_provider_upstream(&prev_cfg);
    let prev_type = prev_up["type"].as_str().unwrap_or("");
    let prev_base = prev_up["base_url"].as_str().unwrap_or("").trim();
    let prev_sh = prev_cfg["desktop"]["host"].as_str().unwrap_or("").trim();
    let prev_sp = prev_cfg["desktop"]["port"].as_u64().unwrap_or(1234);
    let new_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let same_type = new_type.eq_ignore_ascii_case(prev_type);
    let eff_new_base = if !new_base.is_empty() {
        new_base.as_str()
    } else if same_type && !obj.contains_key("base_url") {
        prev_base
    } else {
        ""
    };
    let eff_new_sh = obj
        .get("strata_host")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(prev_sh);
    let eff_new_sp = obj
        .get("strata_port")
        .and_then(|v| v.as_u64())
        .filter(|&n| n > 0)
        .unwrap_or(prev_sp);
    let prev_origin = effective_connection_origin(prev_type, prev_base, prev_sh, prev_sp);
    let new_origin = effective_connection_origin(new_type, eff_new_base, eff_new_sh, eff_new_sp);
    let eff_proxy = |key: &str| -> Option<&str> {
        if obj.contains_key(key) {
            obj.get(key).and_then(|v| v.as_str())
        } else {
            prev_cfg["proxy"][key].as_str()
        }
    };
    let proxy_ok = proxy_url_origin_unchanged(
        eff_proxy("lms_proxy_url"),
        prev_cfg["proxy"]["lms_proxy_url"].as_str(),
    ) && proxy_url_origin_unchanged(
        eff_proxy("lms2_proxy_url"),
        prev_cfg["proxy"]["lms2_proxy_url"].as_str(),
    );
    let same_origin = prev_origin.is_some() && new_origin == prev_origin && proxy_ok;

    let prev = st.db.get_setting("llm_connection");
    let clear_key = obj
        .remove("clear_api_key")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let key_sent = obj.get("api_key").and_then(|v| v.as_str());
    let key_omitted_or_masked = !obj.contains_key("api_key")
        || key_sent == Some(MASKED_SECRET)
        || obj.get("api_key").map(|v| v.is_null()).unwrap_or(false);
    if clear_key {
        obj.insert("api_key".to_string(), json!(""));
    } else if key_omitted_or_masked {
        if same_origin {
            if let Some(ref p) = prev {
                if let Some(pk) = p
                    .get("api_key")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    obj.insert("api_key".to_string(), json!(pk));
                } else {
                    obj.remove("api_key");
                }
            } else {
                obj.remove("api_key");
            }
        } else {
            obj.remove("api_key");
        }
    }
    if let Some(eh) = obj.get_mut("extra_headers") {
        let prev_eh = prev
            .as_ref()
            .and_then(|p| p.get("extra_headers"))
            .unwrap_or(&prev_up["extra_headers"]);
        restore_masked_headers(eh, prev_eh, same_origin);
    }
    let val = Value::Object(obj);
    if let Err(e) = st.db.set_setting("llm_connection", &val) {
        return Err(api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to persist connection: {e}"),
        ));
    }
    if val["type"].as_str() == Some("gemini") {
        if clear_key {
            let _ = st.db.delete_setting("gemini_api_key");
        } else if let Some(k) = val["api_key"].as_str() {
            if !k.is_empty() {
                if let Err(e) = st.db.set_setting("gemini_api_key", &json!(k)) {
                    return Err(api_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to persist Gemini key: {e}"),
                    ));
                }
            }
        }
    }
    invalidate_config_cache();
    crate::strata::probe_clear();
    let cfg = load_config(&st.db);
    let gkey = get_gemini_api_key(&st.db);
    let models = crate::engines::test_engine_connection(&st.http, &cfg, &gkey, 5.0).await;
    Ok(Json(json!({
        "ok": true,
        "connection": build_connection_view(&cfg),
        "models": models,
    })))
}

async fn test_connection_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let mut cfg = load_config(&st.db);
    let prev_up = get_provider_upstream(&cfg);
    let prev_type = prev_up["type"].as_str().unwrap_or("").to_string();
    let prev_base = prev_up["base_url"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let prev_sh = cfg["desktop"]["host"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let prev_sp = cfg["desktop"]["port"].as_u64().unwrap_or(1234);
    let prev_lms = cfg["proxy"]["lms_proxy_url"].as_str().map(str::to_string);
    let prev_lms2 = cfg["proxy"]["lms2_proxy_url"].as_str().map(str::to_string);
    if let Some(obj) = body.as_object() {
        for key in ["lms2_proxy_url", "lms_proxy_url"] {
            if let Some(u) = obj.get(key).and_then(|v| v.as_str()).map(str::trim) {
                if !u.is_empty() {
                    validate_outbound_url(u, false, false).await?;
                }
            }
        }
        if let Some(sh) = obj.get("strata_host").and_then(|v| v.as_str()) {
            validate_strata_host(sh).await?;
        }
        if let Some(new_base) = obj.get("base_url").and_then(|v| v.as_str()).map(str::trim) {
            if !new_base.is_empty() {
                validate_outbound_url(new_base, false, false).await?;
            }
        }
        let new_type = obj
            .get("type")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&prev_type);
        let same_type = new_type.eq_ignore_ascii_case(&prev_type);
        let eff_new_base = obj
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(if same_type && !obj.contains_key("base_url") {
                Some(prev_base.as_str())
            } else {
                None
            })
            .unwrap_or("");
        let eff_new_sh = obj
            .get("strata_host")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&prev_sh);
        let eff_new_sp = obj
            .get("strata_port")
            .and_then(|v| v.as_u64())
            .filter(|&n| n > 0)
            .unwrap_or(prev_sp);
        let prev_origin = effective_connection_origin(&prev_type, &prev_base, &prev_sh, prev_sp);
        let new_origin =
            effective_connection_origin(new_type, eff_new_base, eff_new_sh, eff_new_sp);
        let eff_proxy = |key: &str, prev: Option<&str>| -> Option<String> {
            if obj.contains_key(key) {
                obj.get(key).and_then(|v| v.as_str()).map(str::to_string)
            } else {
                prev.map(str::to_string)
            }
        };
        let proxy_ok = proxy_url_origin_unchanged(
            eff_proxy("lms_proxy_url", prev_lms.as_deref()).as_deref(),
            prev_lms.as_deref(),
        ) && proxy_url_origin_unchanged(
            eff_proxy("lms2_proxy_url", prev_lms2.as_deref()).as_deref(),
            prev_lms2.as_deref(),
        );
        let same_origin = prev_origin.is_some() && new_origin == prev_origin && proxy_ok;
        if let Some(prov) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
            if !same_origin {
                if !obj
                    .get("api_key")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty() && s != MASKED_SECRET)
                    .unwrap_or(false)
                {
                    prov.insert("api_key".to_string(), json!(""));
                }
                if !obj.contains_key("extra_headers") {
                    prov.insert("extra_headers".to_string(), json!({}));
                }
            }
            for (k, v) in obj {
                if k == "api_key" && v.as_str() == Some(MASKED_SECRET) {
                    if !same_origin {
                        prov.insert("api_key".to_string(), json!(""));
                    }
                    continue;
                }
                prov.insert(k.clone(), v.clone());
            }
            if let Some(eh) = prov.get_mut("extra_headers") {
                restore_masked_headers(eh, &prev_up["extra_headers"], same_origin);
            }
        }
        if !same_origin {
            if let Some(s) = cfg.get_mut("strata").and_then(|v| v.as_object_mut()) {
                let explicit_key = obj
                    .get("api_key")
                    .and_then(|v| v.as_str())
                    .filter(|k| !k.is_empty() && *k != MASKED_SECRET);
                if let Some(k) = explicit_key {
                    s.insert("api_key".to_string(), json!(k));
                } else {
                    s.insert("api_key".to_string(), json!(""));
                }
            }
        }
        if let Some(sh) = obj
            .get("strata_host")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            if let Some(d) = cfg.get_mut("desktop").and_then(|v| v.as_object_mut()) {
                d.insert("host".to_string(), json!(sh.trim()));
            }
        }
        if let Some(sp) = obj
            .get("strata_port")
            .and_then(|v| v.as_u64())
            .filter(|&n| n > 0)
        {
            if let Some(d) = cfg.get_mut("desktop").and_then(|v| v.as_object_mut()) {
                d.insert("port".to_string(), json!(sp));
            }
        }
        if let Some(pm) = obj
            .get("proxy_mode")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            if let Some(p) = cfg.get_mut("proxy").and_then(|v| v.as_object_mut()) {
                p.insert("mode".to_string(), json!(pm.trim()));
            }
        }
        if let Some(u) = obj.get("lms2_proxy_url").and_then(|v| v.as_str()) {
            if let Some(p) = cfg.get_mut("proxy").and_then(|v| v.as_object_mut()) {
                p.insert("lms2_proxy_url".to_string(), json!(u.trim()));
            }
        }
        if let Some(u) = obj.get("lms_proxy_url").and_then(|v| v.as_str()) {
            if let Some(p) = cfg.get_mut("proxy").and_then(|v| v.as_object_mut()) {
                p.insert("lms_proxy_url".to_string(), json!(u.trim()));
            }
        }
    }
    if let Some(prov) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
        if prov.get("api_key").and_then(|v| v.as_str()) == Some(MASKED_SECRET) {
            prov.insert("api_key".to_string(), json!(""));
        }
    }
    let gkey = get_gemini_api_key(&st.db);
    let res = crate::engines::test_engine_connection(&st.http, &cfg, &gkey, 5.0).await;
    Ok(Json(res))
}

async fn list_profiles_handler(
    _auth: RequireRoot,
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
    _auth: RequireRoot,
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

    let existing_prof = profiles
        .iter()
        .find(|p| p["id"].as_str() == Some(&pid))
        .cloned();
    // Validate outbound URLs on the profile before saving or restoring secrets.
    for url_opt in [
        body.get("base_url").and_then(|v| v.as_str()),
        body.get("connection")
            .and_then(|c| c.get("base_url"))
            .and_then(|v| v.as_str()),
        body.get("lms2_proxy_url").and_then(|v| v.as_str()),
        body.get("lms_proxy_url").and_then(|v| v.as_str()),
        body.get("connection")
            .and_then(|c| c.get("lms2_proxy_url"))
            .and_then(|v| v.as_str()),
        body.get("connection")
            .and_then(|c| c.get("lms_proxy_url"))
            .and_then(|v| v.as_str()),
    ] {
        if let Some(u) = url_opt.map(str::trim).filter(|s| !s.is_empty()) {
            validate_outbound_url(u, false, false).await?;
        }
    }
    for sh in [
        body.get("strata_host").and_then(|v| v.as_str()),
        body.get("connection")
            .and_then(|c| c.get("strata_host"))
            .and_then(|v| v.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        validate_strata_host(sh).await?;
    }

    let stored_conn = st.db.get_setting("llm_connection");
    let field_str = |v: &Value, key: &str| -> Option<String> {
        v.get(key)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                v.get("connection")
                    .and_then(|c| c.get(key))
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
    };
    let field_u64 = |v: &Value, key: &str| -> u64 {
        v.get(key)
            .and_then(|x| x.as_u64())
            .filter(|&n| n > 0)
            .or_else(|| {
                v.get("connection")
                    .and_then(|c| c.get(key))
                    .and_then(|x| x.as_u64())
                    .filter(|&n| n > 0)
            })
            .unwrap_or(1234)
    };
    let conn_origin = |v: &Value| -> Option<String> {
        let ptype = field_str(v, "type").unwrap_or_default();
        let base = field_str(v, "base_url").unwrap_or_default();
        let sh = field_str(v, "strata_host").unwrap_or_default();
        let sp = field_u64(v, "strata_port");
        effective_connection_origin(&ptype, &base, &sh, sp)
    };
    let ref_matches = |reference: Option<&Value>| -> bool {
        let Some(r) = reference else {
            return false;
        };
        let new_orig = conn_origin(&body);
        let ref_orig = conn_origin(r);
        let new_lms = field_str(&body, "lms_proxy_url");
        let ref_lms = field_str(r, "lms_proxy_url");
        let new_lms2 = field_str(&body, "lms2_proxy_url");
        let ref_lms2 = field_str(r, "lms2_proxy_url");
        ref_orig.is_some()
            && new_orig == ref_orig
            && proxy_url_origin_unchanged(new_lms.as_deref(), ref_lms.as_deref())
            && proxy_url_origin_unchanged(new_lms2.as_deref(), ref_lms2.as_deref())
    };
    let same_origin_ep = ref_matches(existing_prof.as_ref());
    let same_origin_sc = ref_matches(stored_conn.as_ref());

    let restore_key = |field_key: Option<&str>, nested: bool| -> Option<Value> {
        if field_key == Some(MASKED_SECRET) {
            if same_origin_ep {
                if let Some(ref ep) = existing_prof {
                    let k = if nested {
                        &ep["connection"]["api_key"]
                    } else {
                        &ep["api_key"]
                    };
                    if k.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                        return Some(k.clone());
                    }
                }
            }
            if same_origin_sc {
                if let Some(ref sc) = stored_conn {
                    if sc["api_key"]
                        .as_str()
                        .map(|s| !s.is_empty())
                        .unwrap_or(false)
                    {
                        return Some(sc["api_key"].clone());
                    }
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
        } else if o.get("api_key").and_then(|v| v.as_str()) == Some(MASKED_SECRET) {
            o.remove("api_key");
        }
        if let Some(conn_obj) = o.get_mut("connection").and_then(|v| v.as_object_mut()) {
            if let Some(k) = nested_restored {
                conn_obj.insert("api_key".to_string(), k);
            } else if conn_obj.get("api_key").and_then(|v| v.as_str()) == Some(MASKED_SECRET) {
                conn_obj.remove("api_key");
            }
            if let Some(eh) = conn_obj.get_mut("extra_headers") {
                let prev_eh = existing_prof
                    .as_ref()
                    .and_then(|ep| ep.get("connection").and_then(|c| c.get("extra_headers")))
                    .or_else(|| stored_conn.as_ref().and_then(|sc| sc.get("extra_headers")))
                    .cloned()
                    .unwrap_or(Value::Null);
                let eh_same_origin = if existing_prof.is_some() {
                    same_origin_ep
                } else {
                    same_origin_sc
                };
                restore_masked_headers(eh, &prev_eh, eh_same_origin);
            }
        }
    }
    if let Some(pos) = profiles.iter().position(|p| p["id"].as_str() == Some(&pid)) {
        profiles[pos] = body.clone();
    } else {
        profiles.push(body.clone());
    }
    st.db
        .set_setting("llm_profiles", &json!(profiles))
        .map_err(|e| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save profile: {e}"),
            )
        })?;
    let safe_profile = redact_profile(body);
    let safe_profiles: Vec<Value> = profiles.into_iter().map(redact_profile).collect();
    Ok(Json(
        json!({"ok": true, "profile": safe_profile, "profiles": safe_profiles}),
    ))
}

async fn activate_profile_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let Some(prof) = profiles
        .into_iter()
        .find(|p| p["id"].as_str() == Some(&pid))
    else {
        return Err(api_err(StatusCode::NOT_FOUND, "Profile not found"));
    };
    let mut conn = prof
        .get("connection")
        .cloned()
        .unwrap_or_else(|| prof.clone());
    // Normalize the provider type BEFORE saving, using the effective type
    // (top-level first, then nested) — a pre-v5.10.6 profile may carry only
    // `connection.type`. Without this the saved connection did not
    // self-identify its provider type and the effective type could drift to
    // whatever the env/legacy layers assert (Strata when STRATA_HOST is set).
    if let Some(co) = conn.as_object_mut() {
        let has_type = co
            .get("type")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !has_type {
            // Top-level profile fields (name/id) carry no type; the type lives
            // either nested under connection.type, or on the profile itself
            // when saved flat (body.type). Check both before defaulting.
            let nested_type = co
                .get("connection")
                .and_then(|c| c.get("type"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    prof.get("type")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                });
            co.insert(
                "type".to_string(),
                json!(nested_type
                    .map(|t| t.trim().to_lowercase())
                    .unwrap_or_else(|| "llama_cpp".to_string())),
            );
        }
    }
    if let Some(co) = conn.as_object() {
        for key in ["base_url", "lms2_proxy_url", "lms_proxy_url"] {
            if let Some(u) = co.get(key).and_then(|v| v.as_str()).map(str::trim) {
                if !u.is_empty() {
                    validate_outbound_url(u, false, false).await?;
                }
            }
        }
        if let Some(sh) = co.get("strata_host").and_then(|v| v.as_str()) {
            validate_strata_host(sh).await?;
        }
    }
    if let Err(e) = st.db.set_setting("llm_connection", &conn) {
        return Err(api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to activate profile: {e}"),
        ));
    }
    invalidate_config_cache();
    crate::strata::probe_clear();
    let cfg = load_config(&st.db);
    Ok(Json(
        json!({"ok": true, "connection": build_connection_view(&cfg)}),
    ))
}

async fn delete_profile_handler(
    _auth: RequireRoot,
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
    st.db
        .set_setting("llm_profiles", &json!(profiles))
        .map_err(|e| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to delete profile: {e}"),
            )
        })?;
    let safe_profiles: Vec<Value> = profiles.into_iter().map(redact_profile).collect();
    Ok(Json(json!({"ok": true, "profiles": safe_profiles})))
}

async fn get_config_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let (_, is_root) = auth_is_root(&st.db, &sess);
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
    let profiles: Vec<Value> = if is_root {
        st.db
            .get_setting("llm_profiles")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .map(redact_profile)
            .collect()
    } else {
        Vec::new()
    };
    let has_saved_conn = st
        .db
        .get_setting("llm_connection")
        .and_then(|v| v.as_object().map(|o| !o.is_empty()))
        .unwrap_or(false);
    let has_env_conn = [
        "LLM_BASE_URL",
        "AGY_LOCAL_CONFIG",
        "STRATA_HOST",
        "GEMINI_API_KEY",
    ]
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
    let llama_slots = llama_slots::slot_cache_status(&st.db, &st.http).await;
    let mcp_view: Vec<Value> = if is_root {
        list_servers(&st.db)
            .into_iter()
            .map(redact_mcp_server)
            .collect()
    } else {
        Vec::new()
    };
    Ok(Json(json!({
        "config": if is_root { cfg } else { json!({"provider": {"type": conn_view["type"], "model": conn_view["model"]}}) },
        "connection": if is_root { conn_view } else { json!({"type": conn_view["type"], "label": conn_view["label"], "model": conn_view["model"]}) },
        "profiles": profiles,
        "needs_setup": if is_root { !(has_saved_conn || has_env_conn) } else { false },
        "presets": presets,
        "workspaces": if is_root { workspaces } else { vec![get_default_workspace()] },
        "default_workspace": get_default_workspace(),
        "host_exec": is_root && host_exec_available(),
        "mcp_servers": mcp_view,
        "personas": st.db.list_personas(),
        "templates": st.db.list_templates(),
        "idle_unload_minutes": idle_unload,
        "llama_slots": llama_slots,
        "mandatory_notes_enabled": st.db.get_setting("mandatory_notes_enabled").and_then(|v| v.as_bool()).unwrap_or(true),
        "gemini_configured": !get_gemini_api_key(&st.db).is_empty(),
        "strata_url": if is_root { strata_url } else { String::new() },
        "proxy": if is_root { proxy_info } else { None },
    })))
}

async fn get_settings_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let caching = st
        .db
        .get_setting(llama_slots::SETTING_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let golden = st
        .db
        .get_setting(llama_slots::SETTING_KEY_GOLDEN)
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let golden_blocking = llama_slots::golden_blocking_enabled(&st.db);
    let cram_mib = st
        .db
        .get_setting(llama_slots::SETTING_KEY_CRAM_MIB)
        .and_then(|v| v.as_i64())
        .unwrap_or(4096);
    let mandatory_notes = st.manager.mandatory_notes_enabled();
    Ok(Json(json!({
        "idle_unload_minutes": st.db.get_setting("idle_unload_minutes").unwrap_or(json!(30)),
        "auto_resume_enabled": st.db.get_setting("auto_resume_enabled").unwrap_or(json!(true)),
        "llama_slot_caching": caching,
        "llama_golden_prefill": golden,
        "llama_golden_blocking": golden_blocking,
        "llama_cram_mib": cram_mib,
        "mandatory_notes_enabled": mandatory_notes,
        "gemini_api_key_set": !get_gemini_api_key(&st.db).is_empty(),
        "subagents_enabled": st.manager.subagents_enabled(),
        "native_subagents_enabled": st.manager.native_subagents_enabled(),
        "subagents_max_parallel": st.manager.subagents_max_parallel(),
    })))
}

async fn llama_slots_status_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let status = llama_slots::slot_cache_status(&st.db, &st.http).await;
    Ok(Json(status))
}

async fn llama_slots_bake_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let active_turns = st.manager.active_turns_count();
    if active_turns > 0 {
        llama_slots::record_slot_event("http_bake", format!("skipped active_turns={active_turns}"));
        return Ok(Json(json!({
            "ok": false,
            "skipped": true,
            "reason": "turn currently active"
        })));
    }
    llama_slots::record_slot_event("http_bake", "executing");
    let res = llama_slots::bake_golden_slot(&st.db, &st.http).await;
    Ok(Json(res))
}

/// v5.10.0: blocking pre-flight for the UI. Called when the user focuses the
/// composer / before enabling Send on a llama.cpp provider: runs the golden
/// bake/restore (with live progress in the settings blob) and returns its
/// result so the chat can show a progress banner instead of racing the first
/// message against a cold slot. Idempotent — a no-op once the slot is warm
/// this run, and re-bakes automatically when the static-prefix hash changed
/// (MCP list edits, persona changes, mandatory-notes toggle flips).
async fn llama_slots_ensure_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let active_turns = st.manager.active_turns_count();
    if active_turns > 0 {
        llama_slots::record_slot_event(
            "http_ensure",
            format!("skipped active_turns={active_turns}"),
        );
        tracing::info!(
            active_turns,
            "kv_diag: /api/llama-slots/ensure skipped (turn active)"
        );
        return Ok(Json(json!({
            "ok": true,
            "skipped": true,
            "reason": "turn currently active"
        })));
    }
    if let Some((_, active_cid, n_tok)) = llama_slots::active_slot_conversation() {
        llama_slots::record_slot_event(
            "http_ensure",
            format!("skipped active_conv={active_cid} n_tok={n_tok}"),
        );
        tracing::info!(
            active_cid = %active_cid,
            n_tok,
            "kv_diag: /api/llama-slots/ensure skipped (conversation active in slot 0)"
        );
        return Ok(Json(json!({
            "ok": true,
            "skipped": true,
            "reason": "conversation KV cache active in slot 0"
        })));
    }
    llama_slots::record_slot_event("http_ensure", "executing");
    let res = llama_slots::ensure_golden_prefill_blocking(&st.db, &st.http).await;
    Ok(Json(res))
}

async fn patch_settings_handler(
    RequireRoot(sess): RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    if let Some(obj) = body.as_object() {
        validate_mutable_settings_keys(obj).map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
        for (k, v) in obj {
            validate_setting_value(k, v).map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
        }
        for (k, v) in obj {
            if k == "gemini_api_key" && matches!(v.as_str(), Some(MASKED_SECRET | "***")) {
                continue;
            }
            if k == "default_workspace" {
                let raw_ws = v.as_str().unwrap_or("").trim();
                if !raw_ws.is_empty()
                    && crate::tools::canonicalize_partial_strict(std::path::Path::new(raw_ws))
                        .is_err()
                {
                    return Err(api_err(
                        StatusCode::BAD_REQUEST,
                        "default_workspace path could not be resolved",
                    ));
                }
            }
            st.db.set_setting(k, v).map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to persist setting '{k}': {e}"),
                )
            })?;
        }
        invalidate_config_cache();
    }
    get_settings_handler(AuthSession(sess), State(st)).await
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

async fn push_unsubscribe_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let ep = body["endpoint"].as_str().unwrap_or("");
    let subs = remove_subscription(&st.db, ep);
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

async fn push_test_handler(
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

async fn list_mcp_handler(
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

async fn add_mcp_handler(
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

async fn patch_mcp_handler(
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

async fn delete_mcp_handler(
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

async fn import_mcp_handler(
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

async fn set_mcp_scan_dirs_handler(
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

async fn scan_mcp_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let db = st.db.clone();
    let out = tokio::task::spawn_blocking(move || scan_directories(&db, None, 3))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(out))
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
