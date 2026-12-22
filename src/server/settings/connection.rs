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
use super::redact::{redact_connection_secrets, redact_profile, redact_extra_headers, restore_masked_headers, MASKED_SECRET};
use super::validate::{validate_setting_value, validate_strata_host, validate_outbound_url, effective_connection_origin, proxy_url_origin_unchanged, format_origin_tuple};

use super::super::common::{
    api_err, auth_is_root, origin_host_from_headers, ApiErr, AuthSession, RequireRoot,
};

pub(in crate::server) fn build_connection_view(cfg: &Value) -> Value {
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

pub(in crate::server) async fn get_connection_handler(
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

pub(in crate::server) async fn put_connection_handler(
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

pub(in crate::server) async fn test_connection_handler(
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
