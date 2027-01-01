//! Thin dispatchers over `probe/` for engine status, model listing, connection tests, and read-only readiness.
//! Split 1:1 from `engines.rs` (v5.23.0).

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::config::provider_presets;
use crate::db::Database;
use crate::providers::{clean_model_display_name, get_provider_upstream, normalize_v1_base_url};
use crate::strata::effective_api_key;
use crate::util::json_string_map;

use super::probe::probe_llama_cpp;
use super::probe::{probe_gemini, probe_lm_studio, probe_ollama, probe_openai_compat, probe_vllm};

/// Overlay last-live reasoning caps onto a probe result that reported no levels
/// (idle/unloaded server), when a stored snapshot exists for the same
/// (provider, base_url, model). Returns `None` when the probe already reported
/// live levels or no snapshot exists — heuristics are never invented here.
/// Marks the result `reasoning_caps_source = "db"` so the frontend and logs can
/// distinguish restored caps from live ones.
pub fn restore_reasoning_caps_from_db(
    db: &Database,
    provider_type: &str,
    base_url: &str,
    model: &str,
    mut st: Value,
) -> Value {
    if st["reasoning_levels"]
        .as_array()
        .map(|a| !a.is_empty())
        .unwrap_or(false)
    {
        return st;
    }
    if let Some(stored) = db.reasoning_caps_get(provider_type, base_url, model) {
        if stored["reasoning_levels"]
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            st["reasoning_levels"] = stored["reasoning_levels"].clone();
            st["default_reasoning_level"] = stored["default_reasoning_level"].clone();
            st["native_reasoning_effort"] = stored["native_reasoning_effort"].clone();
            st["reasoning_effort_rejected"] = stored["reasoning_effort_rejected"].clone();
            st["supports_thinking_toggle"] = stored["supports_thinking_toggle"].clone();
            if stored["capabilities"].is_object() {
                st["capabilities"] = stored["capabilities"].clone();
            }
            st["reasoning_caps_source"] = json!("db");
        }
    }
    st
}

/// Persist live-probed reasoning caps only when the probe actually reached the
/// server and reported levels. Auth errors and empty/ heuristic results are
/// never stored, so an idle poll can never overwrite real caps with guesses.
/// Returns `st` marked `reasoning_caps_source = "live"` when caps were
/// persisted, or `st` unchanged when the probe was unreachable, auth-errored,
/// or reported no levels.
pub fn persist_reasoning_caps_to_db(
    db: &Database,
    provider_type: &str,
    base_url: &str,
    st: &Value,
) -> Value {
    if !st["desktop_reachable"].as_bool().unwrap_or(false)
        || st["auth_error"].as_bool().unwrap_or(false)
    {
        return st.clone();
    }
    let model = st["model"].as_str().unwrap_or("");
    let levels = st["reasoning_levels"]
        .as_array()
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if !levels {
        return st.clone();
    }
    let caps = json!({
        "reasoning_levels": st["reasoning_levels"].clone(),
        "default_reasoning_level": st["default_reasoning_level"].clone(),
        "native_reasoning_effort": st["native_reasoning_effort"].clone(),
        "reasoning_effort_rejected": st["reasoning_effort_rejected"].clone(),
        "supports_thinking_toggle": st["supports_thinking_toggle"].clone(),
        "capabilities": st["capabilities"].clone(),
    });
    let _ = db.reasoning_caps_store(provider_type, base_url, model, &caps);
    let mut out = st.clone();
    out["reasoning_caps_source"] = json!("live");
    out
}

pub async fn probe_engine_status(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
    db: Option<&Database>,
) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let label = up["label"].as_str().unwrap_or(ptype);
    let bu = up["base_url"].as_str().unwrap_or("");
    let ak = up["api_key"].as_str().unwrap_or("");
    let mdl = up["model"].as_str().unwrap_or("auto");
    let hdrs = json_string_map(&up["extra_headers"]);
    let mac = cfg["desktop"]["mac"].as_str().unwrap_or("");
    let supports_wol = ptype == "strata" || !mac.trim().is_empty();

    let mut st = match ptype {
        "strata" => {
            let mut st = crate::strata::get_full_status(client, cfg, false).await;
            st["provider_type"] = json!("strata");
            st["provider_label"] = json!("Strata Engine");
            st["base_url"] = json!(bu);
            st["supports_wol"] = json!(true);
            if st.get("supports_load").is_none() {
                st["supports_load"] = json!(true);
            }
            if st.get("supports_unload").is_none() {
                st["supports_unload"] = json!(true);
            }
            if st.get("loaded_models").is_none() {
                if let Some(m) = st["model"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .filter(|_| st["loaded"].as_bool() == Some(true))
                {
                    st["loaded_models"] = json!([clean_model_display_name(m)]);
                } else {
                    st["loaded_models"] = json!([]);
                }
            }
            if st.get("models").is_none() {
                if let Some(m) = st["model"].as_str().filter(|s| !s.is_empty()) {
                    st["models"] = json!([clean_model_display_name(m)]);
                } else {
                    st["models"] = json!([]);
                }
            }
            st
        }
        "gemini" => {
            let eff = effective_api_key(ak).unwrap_or(gemini_key);
            probe_gemini(client, label, mdl, eff, 5.0, false).await
        }
        "llama_cpp" => {
            probe_llama_cpp(client, label, bu, mdl, ak, &hdrs, 3.5, mac, supports_wol).await
        }
        "ollama" => probe_ollama(client, label, bu, mdl, ak, &hdrs, 3.5, mac, supports_wol).await,
        "lm_studio" => {
            probe_lm_studio(client, label, bu, mdl, ak, &hdrs, 3.5, mac, supports_wol).await
        }
        "vllm" => probe_vllm(client, label, bu, mdl, ak, &hdrs, 3.5, mac, supports_wol).await,
        _ => {
            probe_openai_compat(
                client,
                ptype,
                label,
                bu,
                mdl,
                ak,
                &hdrs,
                3.5,
                mac,
                supports_wol,
            )
            .await
        }
    };
    if let Some(db) = db {
        // Live hit: persist caps before returning so an idle poll can
        // restore them later. The helpers gate on reachability and
        // non-empty levels, so auth errors and heuristics never persist.
        st = persist_reasoning_caps_to_db(db, ptype, bu, &st);
        // Idle/unloaded: restore last-live caps instead of falling back
        // to the heuristic low/medium/high default.
        let model = st["model"].as_str().unwrap_or(mdl).to_string();
        st = restore_reasoning_caps_from_db(db, ptype, bu, &model, st);
    }
    st
}

pub async fn list_engine_models(
    client: &reqwest::Client,
    provider_type: &str,
    base_url: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
    db: Option<&Database>,
) -> Value {
    let ptype = provider_type.trim().to_lowercase();
    let presets = provider_presets();
    let label = presets[&ptype]["label"]
        .as_str()
        .unwrap_or(&ptype)
        .to_string();

    if ptype == "gemini" {
        let mut st = probe_gemini(client, &label, "auto", api_key, timeout_secs, true).await;
        let ok = st["desktop_reachable"].as_bool().unwrap_or(false);
        let st = if let Some(db) = db {
            st = persist_reasoning_caps_to_db(db, &ptype, "", &st);
            let model = st["model"].as_str().unwrap_or("auto").to_string();
            restore_reasoning_caps_from_db(db, &ptype, "", &model, st)
        } else {
            st
        };
        return json!({
            "ok": ok,
            "auth_error": st["auth_error"],
            "http_status": st["http_status"],
            "engine": label,
            "engine_mode": st["engine_mode"],
            "models": st["models"],
            "loaded_models": st["loaded_models"],
            "models_detail": st["models_detail"],
            "context_native": st["context_native"],
            "reasoning_levels": st["reasoning_levels"],
            "default_reasoning_level": st["default_reasoning_level"],
            "native_reasoning_effort": st["native_reasoning_effort"],
            "capabilities": st["capabilities"],
            "latency_ms": st["latency_ms"],
            "reasoning_caps_source": st["reasoning_caps_source"].clone(),
            "error": st["error"],
        });
    }

    let norm_base = normalize_v1_base_url(base_url);
    if norm_base.is_empty() {
        return json!({"ok": false, "models": [], "error": "Base URL is required.", "latency_ms": 0});
    }
    if let Err(e) = crate::util::validate_outbound_url_resolved(&norm_base, false, false).await {
        return json!({"ok": false, "models": [], "error": format!("Invalid endpoint URL: {e}"), "latency_ms": 0});
    }
    let clamped = if timeout_secs.is_finite() {
        timeout_secs.clamp(0.1, 60.0)
    } else {
        5.0
    };

    let mut st = match ptype.as_str() {
        "strata" => {
            let (h, p) = crate::strata::extract_url_host_port(&norm_base);
            let tmp_cfg = json!({
                "provider": {
                    "type": "strata",
                    "base_url": norm_base,
                    "api_key": api_key,
                    "model": "auto",
                    "extra_headers": extra_headers,
                },
                "desktop": {"host": h, "port": p, "mac": ""},
                "strata": {"api_key": api_key, "model": "auto"},
                "proxy": {"mode": "direct", "direct_url": norm_base},
            });
            crate::strata::get_full_status(client, &tmp_cfg, true).await
        }
        "llama_cpp" => {
            probe_llama_cpp(
                client,
                &label,
                &norm_base,
                "auto",
                api_key,
                extra_headers,
                clamped,
                "",
                false,
            )
            .await
        }
        "ollama" => {
            probe_ollama(
                client,
                &label,
                &norm_base,
                "auto",
                api_key,
                extra_headers,
                clamped,
                "",
                false,
            )
            .await
        }
        "lm_studio" => {
            probe_lm_studio(
                client,
                &label,
                &norm_base,
                "auto",
                api_key,
                extra_headers,
                clamped,
                "",
                false,
            )
            .await
        }
        "vllm" => {
            probe_vllm(
                client,
                &label,
                &norm_base,
                "auto",
                api_key,
                extra_headers,
                clamped,
                "",
                false,
            )
            .await
        }
        _ => {
            probe_openai_compat(
                client,
                &ptype,
                &label,
                &norm_base,
                "auto",
                api_key,
                extra_headers,
                clamped,
                "",
                false,
            )
            .await
        }
    };

    let ok = st["desktop_reachable"].as_bool().unwrap_or(false)
        && !st["auth_error"].as_bool().unwrap_or(false);
    let st = if let Some(db) = db {
        st = persist_reasoning_caps_to_db(db, &ptype, &norm_base, &st);
        let model = st["model"].as_str().unwrap_or("auto").to_string();
        restore_reasoning_caps_from_db(db, &ptype, &norm_base, &model, st)
    } else {
        st
    };
    json!({
        "ok": ok,
        "auth_error": st["auth_error"],
        "http_status": st["http_status"],
        "engine": label,
        "engine_mode": st["engine_mode"],
        "models": st["models"],
        "loaded_models": st["loaded_models"],
        "models_detail": st["models_detail"],
        "loaded": st["loaded"],
        "sleeping": st["sleeping"],
        "loading": st["loading"],
        "context_native": st["context_native"],
        "reasoning_levels": st["reasoning_levels"],
        "default_reasoning_level": st["default_reasoning_level"],
        "native_reasoning_effort": st["native_reasoning_effort"],
        "capabilities": st["capabilities"],
        "supports_load": st["supports_load"],
        "supports_unload": st["supports_unload"],
        "latency_ms": st["latency_ms"],
        "reasoning_caps_source": st["reasoning_caps_source"].clone(),
        "error": if ok { Value::Null } else { st["error"].clone() },
    })
}

/// Probe an exact connection config (preserving configured model, host/port,
/// proxy mode, extra headers, and API keys) for Settings Test / Save.
pub async fn test_engine_connection(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
    timeout_secs: f64,
    db: Option<&Database>,
) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let label = up["label"].as_str().unwrap_or(ptype);
    let bu = up["base_url"].as_str().unwrap_or("");
    let ak = up["api_key"].as_str().unwrap_or("");
    let mdl = up["model"].as_str().unwrap_or("auto");
    let hdrs = json_string_map(&up["extra_headers"]);
    let clamped = if timeout_secs.is_finite() {
        timeout_secs.clamp(0.1, 60.0)
    } else {
        5.0
    };
    let mut st = match ptype {
        "gemini" => {
            let eff = effective_api_key(ak).unwrap_or(gemini_key);
            probe_gemini(client, label, mdl, eff, clamped, true).await
        }
        "strata" => crate::strata::get_full_status(client, cfg, true).await,
        _ if normalize_v1_base_url(bu).is_empty() => {
            return json!({"ok": false, "models": [], "error": "Base URL is required.", "latency_ms": 0});
        }
        _ => {
            let norm_bu = normalize_v1_base_url(bu);
            if let Err(e) =
                crate::util::validate_outbound_url_resolved(&norm_bu, false, false).await
            {
                return json!({"ok": false, "models": [], "error": format!("Invalid endpoint URL: {e}"), "latency_ms": 0});
            }
            match ptype {
                "llama_cpp" => {
                    probe_llama_cpp(client, label, bu, mdl, ak, &hdrs, clamped, "", false).await
                }
                "ollama" => {
                    probe_ollama(client, label, bu, mdl, ak, &hdrs, clamped, "", false).await
                }
                "lm_studio" => {
                    probe_lm_studio(client, label, bu, mdl, ak, &hdrs, clamped, "", false).await
                }
                "vllm" => probe_vllm(client, label, bu, mdl, ak, &hdrs, clamped, "", false).await,
                _ => {
                    probe_openai_compat(
                        client, ptype, label, bu, mdl, ak, &hdrs, clamped, "", false,
                    )
                    .await
                }
            }
        }
    };
    let ok = st["desktop_reachable"].as_bool().unwrap_or(false)
        && !st["auth_error"].as_bool().unwrap_or(false);
    let st = if let Some(db) = db {
        st = persist_reasoning_caps_to_db(db, ptype, bu, &st);
        let model = st["model"].as_str().unwrap_or(mdl).to_string();
        restore_reasoning_caps_from_db(db, ptype, bu, &model, st)
    } else {
        st
    };
    json!({
        "ok": ok,
        "auth_error": st["auth_error"],
        "http_status": st["http_status"],
        "engine": label,
        "engine_mode": st["engine_mode"],
        "model": st["model"],
        "models": st["models"],
        "loaded_models": st["loaded_models"],
        "models_detail": st["models_detail"],
        "loaded": st["loaded"],
        "sleeping": st["sleeping"],
        "loading": st["loading"],
        "context_native": st["context_native"],
        "reasoning_levels": st["reasoning_levels"],
        "default_reasoning_level": st["default_reasoning_level"],
        "native_reasoning_effort": st["native_reasoning_effort"],
        "reasoning_effort_rejected": st["reasoning_effort_rejected"],
        "supports_thinking_toggle": st["supports_thinking_toggle"],
        "capabilities": st["capabilities"],
        "supports_load": st["supports_load"],
        "supports_unload": st["supports_unload"],
        "latency_ms": st["latency_ms"],
        "reasoning_caps_source": st["reasoning_caps_source"].clone(),
        "error": if ok { Value::Null } else { st["error"].clone() },
    })
}

/// Strictly read-only, sleep-safe status check used by the idle-unload monitor
/// and turn-start readiness fast-path. NEVER wakes or loads a model.
pub async fn is_engine_loaded_readonly(
    client: &reqwest::Client,
    cfg: &Value,
    db: Option<&Database>,
) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let st = probe_engine_status(client, cfg, "", db).await;
    json!({
        "provider_type": ptype,
        "reachable": st["desktop_reachable"].as_bool().unwrap_or(false),
        "auth_error": st["auth_error"].as_bool().unwrap_or(false),
        "loaded": st["loaded"].as_bool().unwrap_or(false),
        "sleeping": st["sleeping"].as_bool().unwrap_or(false),
        "loading": st["loading"].as_bool().unwrap_or(false),
        "supports_load": st["supports_load"].as_bool().unwrap_or(false),
        "supports_unload": st["supports_unload"].as_bool().unwrap_or(false),
        "loaded_models": st["loaded_models"].clone(),
        "models": st["models"].clone(),
        "engine_mode": st["engine_mode"].clone(),
        "model": st["model"].clone(),
        "reasoning_levels": st["reasoning_levels"].clone(),
        "default_reasoning_level": st["default_reasoning_level"].clone(),
        "reasoning_caps_source": st["reasoning_caps_source"].clone(),
        "error": st["error"].clone(),
    })
}
