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
use super::validate::url_origin;

use super::super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

pub(in crate::server) const MASKED_SECRET: &str = "••••";

pub(in crate::server) const MUTABLE_SETTINGS_KEYS: &[&str] = &[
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

pub(in crate::server) fn is_sensitive_header_name(k: &str) -> bool {
    let low = k.to_ascii_lowercase();
    [
        "auth", "key", "token", "secret", "cookie", "pass", "pwd", "bearer", "jwt", "session",
        "cred", "sig", "private",
    ]
    .iter()
    .any(|p| low.contains(p))
}

pub(in crate::server) fn redact_extra_headers(hdrs: &Value) -> Value {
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

pub(in crate::server) fn redact_mcp_server(mut srv: Value) -> Value {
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
pub(in crate::server) struct McpTargetKey {
    transport: String,
    command: String,
    args: Vec<String>,
    url_origin: Option<(String, String, u16)>,
}

pub(in crate::server) fn mcp_server_target_key(srv: &Value) -> McpTargetKey {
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

pub(in crate::server) fn restore_masked_mcp_env(srv: &mut Value, prev: Option<&Value>) {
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

pub(in crate::server) fn restore_masked_headers(new_val: &mut Value, prev_headers: &Value, same_origin: bool) {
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
