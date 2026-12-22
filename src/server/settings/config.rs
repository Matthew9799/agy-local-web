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
use super::redact::{redact_connection_secrets, redact_profile, validate_mutable_settings_keys, redact_mcp_server};
use super::connection::build_connection_view;
use super::validate::{validate_setting_value, validate_outbound_url};

use super::super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

pub(in crate::server) async fn get_config_handler(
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

pub(in crate::server) async fn get_settings_handler(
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

pub(in crate::server) async fn llama_slots_status_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let status = llama_slots::slot_cache_status(&st.db, &st.http).await;
    Ok(Json(status))
}

pub(in crate::server) async fn llama_slots_bake_handler(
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
pub(in crate::server) async fn llama_slots_ensure_handler(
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

pub(in crate::server) async fn patch_settings_handler(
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
            if k == "gemini_api_key" && matches!(v.as_str(), Some(super::redact::MASKED_SECRET | "***")) {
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
