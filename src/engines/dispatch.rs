//! Thin dispatchers over `probe/` for engine status, model listing, connection tests, and read-only readiness.
//! Split 1:1 from `engines.rs` (v5.23.0).

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::config::provider_presets;
use crate::providers::{clean_model_display_name, get_provider_upstream, normalize_v1_base_url};
use crate::strata::effective_api_key;
use crate::util::json_string_map;

use super::probe::probe_llama_cpp;
use super::probe::{probe_gemini, probe_lm_studio, probe_ollama, probe_openai_compat, probe_vllm};

pub async fn probe_engine_status(client: &reqwest::Client, cfg: &Value, gemini_key: &str) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let label = up["label"].as_str().unwrap_or(ptype);
    let bu = up["base_url"].as_str().unwrap_or("");
    let ak = up["api_key"].as_str().unwrap_or("");
    let mdl = up["model"].as_str().unwrap_or("auto");
    let hdrs = json_string_map(&up["extra_headers"]);
    let mac = cfg["desktop"]["mac"].as_str().unwrap_or("");
    let supports_wol = ptype == "strata" || !mac.trim().is_empty();

    match ptype {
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
    }
}

pub async fn list_engine_models(
    client: &reqwest::Client,
    provider_type: &str,
    base_url: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
) -> Value {
    let ptype = provider_type.trim().to_lowercase();
    let presets = provider_presets();
    let label = presets[&ptype]["label"]
        .as_str()
        .unwrap_or(&ptype)
        .to_string();

    if ptype == "gemini" {
        let st = probe_gemini(client, &label, "auto", api_key, timeout_secs, true).await;
        let ok = st["desktop_reachable"].as_bool().unwrap_or(false);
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

    let st = match ptype.as_str() {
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
    let st = match ptype {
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
        "error": if ok { Value::Null } else { st["error"].clone() },
    })
}

/// Strictly read-only, sleep-safe status check used by the idle-unload monitor
/// and turn-start readiness fast-path. NEVER wakes or loads a model.
pub async fn is_engine_loaded_readonly(client: &reqwest::Client, cfg: &Value) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let st = probe_engine_status(client, cfg, "").await;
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
        "error": st["error"].clone(),
    })
}
