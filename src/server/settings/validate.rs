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

use super::super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

pub(in crate::server) async fn validate_outbound_url(
    raw: &str,
    require_https: bool,
    block_private: bool,
) -> Result<(), ApiErr> {
    validate_outbound_url_resolved(raw, require_https, block_private)
        .await
        .map(|_| ())
        .map_err(|msg| api_err(StatusCode::BAD_REQUEST, msg))
}

pub(in crate::server) async fn validate_strata_host(host: &str) -> Result<(), ApiErr> {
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

pub(in crate::server) fn validate_setting_value(key: &str, val: &Value) -> Result<(), String> {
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

pub(in crate::server) fn url_origin(raw: &str) -> Option<(String, String, u16)> {
    let u = reqwest::Url::parse(raw.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let port = u.port_or_known_default()?;
    Some((u.scheme().to_ascii_lowercase(), host, port))
}

pub(in crate::server) fn format_origin_tuple(scheme: &str, host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

pub(in crate::server) fn effective_connection_origin(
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

pub(in crate::server) fn proxy_url_origin_unchanged(candidate_opt: Option<&str>, prev_opt: Option<&str>) -> bool {
    match (
        candidate_opt.map(str::trim).filter(|s| !s.is_empty()),
        prev_opt.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (None, None) => true,
        (Some(c), Some(p)) => url_origin(c).is_some() && url_origin(c) == url_origin(p),
        (None, Some(_)) | (Some(_), None) => false,
    }
}

pub(in crate::server) async fn validate_mcp_server_url(srv: &Value) -> Result<(), ApiErr> {
    if let Some(u) = srv.get("url").and_then(|v| v.as_str()).map(str::trim) {
        if !u.is_empty() {
            validate_outbound_url(u, false, false).await?;
        }
    }
    Ok(())
}
