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
use super::redact::{redact_profile, redact_connection_secrets, restore_masked_mcp_env, mcp_server_target_key, McpTargetKey, MASKED_SECRET, restore_masked_headers};
use super::validate::{validate_setting_value, validate_outbound_url, validate_strata_host, effective_connection_origin, proxy_url_origin_unchanged};
use super::connection::build_connection_view;

use super::super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

pub(in crate::server) async fn list_profiles_handler(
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

pub(in crate::server) async fn save_profile_handler(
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

pub(in crate::server) async fn activate_profile_handler(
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

pub(in crate::server) async fn delete_profile_handler(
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
