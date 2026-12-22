use super::wol::empty_reasoning_caps;
use super::urls::{probe_key, strata_base_url, REASONING_ORDER, PROBE_CACHE_TTL, no_redirect_client, strata_upstream_resolved, auth_fingerprint, apply_validated_extra_headers, root_url_preserving_scheme};
use super::http::{http_json_with_headers, tcp_reachable};
use super::reasoning::effective_api_key;
use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use crate::cache::{cache_delete, cache_get, cache_set};
pub fn reasoning_caps_cache_key(root: &str, api_key: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(api_key.unwrap_or("").as_bytes());
    let hx = hex::encode(h.finalize());
    format!("reasoning_caps|{}|{}", root, &hx[..16])
}

/// Build a cache key for reasoning capabilities incorporating both `api_key`
/// and `extra_headers` (delegates to [`reasoning_caps_cache_key`] when no
/// extra headers are present so existing readers remain compatible).
pub fn reasoning_caps_cache_key_with_headers(
    root: &str,
    api_key: Option<&str>,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> String {
    if extra_headers.is_empty() {
        return reasoning_caps_cache_key(root, api_key);
    }
    let fp = auth_fingerprint(api_key, extra_headers);
    format!("reasoning_caps|{}|{}", root, fp)
}

pub async fn probe_reasoning_capabilities(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Value {
    probe_reasoning_capabilities_with_headers(
        client,
        base_url,
        api_key,
        &std::collections::BTreeMap::new(),
    )
    .await
}

pub async fn probe_reasoning_capabilities_with_headers(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Value {
    let root = root_url_preserving_scheme(base_url);
    if root.is_empty() {
        return empty_reasoning_caps();
    }
    // Key by (root, SHA-256(api_key, extra_headers)) so a wrong key/header never
    // serves a cached success from a previous good key.
    let ckey = reasoning_caps_cache_key_with_headers(&root, api_key, extra_headers);
    if let Some(hit) = cache_get(&ckey) {
        return hit;
    }
    let (code, props_opt, _) = http_json_with_headers(
        client,
        &format!("{}/props", root),
        reqwest::Method::GET,
        api_key,
        extra_headers,
        None,
        2.5,
    )
    .await;
    let res = if code == 200 {
        if let Some(props) = props_opt.as_ref() {
            crate::engines::parse_reasoning_caps_from_props(props)
        } else {
            empty_reasoning_caps()
        }
    } else {
        empty_reasoning_caps()
    };
    // Only cache successes: a 401/403 (wrong key) or a transient failure must
    // be re-probed so fixing the key is visible immediately.
    if code == 200 {
        cache_set(&ckey, res.clone(), 30.0);
    }
    res
}

pub async fn get_full_status(
    client: &reqwest::Client,
    cfg: &Value,
    skip_proxy_probes: bool,
) -> Value {
    let (base, api_key_owned, strata_model, extra_headers) = strata_upstream_resolved(cfg);
    let api_key = api_key_owned.as_deref();
    let lms2_url = cfg["proxy"]["lms2_proxy_url"].as_str().unwrap_or("");
    let lms_url = cfg["proxy"]["lms_proxy_url"].as_str().unwrap_or("");
    if base.is_empty() {
        return json!({
            "desktop_reachable": false,
            "auth_error": false,
            "http_status": 0,
            "error": "Invalid Strata host or URL",
            "host": cfg["desktop"]["host"],
            "port": cfg["desktop"]["port"],
            "mac": cfg["desktop"]["mac"],
            "engine": Value::Null,
            "engine_mode": "strata",
            "model": cfg["strata"]["fallback_model"].clone(),
            "models": [],
            "loaded_models": [],
            "loaded": false,
            "sleeping": false,
            "loading": false,
            "supports_wol": true,
            "supports_load": true,
            "supports_unload": true,
            "proxies": {
                "lms2-proxy": {"url": lms2_url, "reachable": false},
                "lms-proxy": {"url": lms_url, "reachable": false},
            }
        });
    }

    let status_url = format!("{}/v1/status", base);
    let ((code, st_opt, raw), lms2_ok, lms_ok) = if skip_proxy_probes {
        (
            http_json_with_headers(
                client,
                &status_url,
                reqwest::Method::GET,
                api_key,
                &extra_headers,
                None,
                3.0,
            )
            .await,
            false,
            false,
        )
    } else {
        tokio::join!(
            http_json_with_headers(
                client,
                &status_url,
                reqwest::Method::GET,
                api_key,
                &extra_headers,
                None,
                3.0
            ),
            tcp_reachable(lms2_url, 1500),
            tcp_reachable(lms_url, 1500)
        )
    };

    let reachable = code == 200 && st_opt.as_ref().map(|v| v.is_object()).unwrap_or(false);
    // Strata's custom /v1/status does not exist on a plain llama-server
    // (404 "File Not Found"). Delegate to the llama.cpp adapter so
    // reachable/loaded/sleeping/context_native/chat_template_caps are accurate.
    if !reachable && code == 404 {
        let mut fb = crate::engines::probe_llama_cpp(
            client,
            "Strata Engine",
            &format!("{base}/v1"),
            &strata_model,
            api_key.unwrap_or(""),
            &extra_headers,
            3.0,
            cfg["desktop"]["mac"].as_str().unwrap_or(""),
            true,
        )
        .await;
        if fb["desktop_reachable"].as_bool() == Some(true)
            || fb["auth_error"].as_bool() == Some(true)
        {
            fb["proxies"] = json!({
                "lms2-proxy": {"url": lms2_url, "reachable": lms2_ok},
                "lms-proxy": {"url": lms_url, "reachable": lms_ok},
            });
            fb["host"] = cfg["desktop"]["host"].clone();
            fb["port"] = cfg["desktop"]["port"].clone();
            fb["mac"] = cfg["desktop"]["mac"].clone();
            fb["supports_wol"] = json!(true);
            return fb;
        }
    }
    let caps = if reachable {
        probe_reasoning_capabilities_with_headers(client, &base, api_key, &extra_headers).await
    } else {
        empty_reasoning_caps()
    };
    let st = st_opt.unwrap_or(Value::Null);
    let gpu = st
        .get("machine")
        .and_then(|m| m.get("gpu"))
        .cloned()
        .unwrap_or(Value::Null);
    let model = if reachable {
        match st.get("model") {
            Some(Value::String(s)) if !s.trim().is_empty() => json!(s),
            Some(Value::Object(m)) => m
                .get("id")
                .or_else(|| m.get("name"))
                .cloned()
                .unwrap_or(Value::Null),
            _ => Value::Null,
        }
    } else {
        cfg["strata"]["fallback_model"].clone()
    };
    let loaded = reachable && st["loaded"].as_bool().unwrap_or(false);
    let model_name = model.as_str().unwrap_or("");
    let loaded_models = if loaded && !model_name.is_empty() {
        json!([crate::providers::clean_model_display_name(model_name)])
    } else {
        json!([])
    };
    let models = if !model_name.is_empty() {
        json!([crate::providers::clean_model_display_name(model_name)])
    } else {
        json!([])
    };

    json!({
        "desktop_reachable": reachable,
        "auth_error": code == 401 || code == 403,
        "http_status": code,
        "error": if reachable { Value::Null } else { json!(raw.chars().take(200).collect::<String>()) },
        "host": cfg["desktop"]["host"],
        "port": cfg["desktop"]["port"],
        "mac": cfg["desktop"]["mac"],
        "engine": if reachable { st["engine"].clone() } else { Value::Null },
        "engine_mode": "strata",
        "model": model,
        "models": models,
        "loaded_models": loaded_models,
        "loaded": loaded,
        "sleeping": false,
        "loading": false,
        "context_native": if reachable { st["context"]["native"].clone() } else { Value::Null },
        "concurrency_serving": if reachable { st["concurrency"]["serving"].as_u64().unwrap_or(1) } else { 1 },
        "gpu": gpu,
        "reasoning_levels": caps["reasoning_levels"],
        "default_reasoning_level": caps["default_reasoning_level"],
        "native_reasoning_effort": caps["native_reasoning_effort"],
        "reasoning_effort_rejected": caps.get("reasoning_effort_rejected").cloned().unwrap_or(json!([])),
        "supports_thinking_toggle": caps.get("supports_thinking_toggle").cloned().unwrap_or(json!(false)),
        "capabilities": caps.get("capabilities").cloned().unwrap_or(json!({})),
        "supports_wol": true,
        "supports_load": true,
        "supports_unload": true,
        "proxies": {
            "lms2-proxy": {"url": lms2_url, "reachable": lms2_ok},
            "lms-proxy": {"url": lms_url, "reachable": lms_ok},
        }
    })
}

pub async fn get_full_status_cached(client: &reqwest::Client, cfg: &Value) -> Value {
    let key = probe_key(cfg, "full");
    if let Some(hit) = cache_get(&key) {
        return hit;
    }
    let st = get_full_status(client, cfg, false).await;
    if st["desktop_reachable"].as_bool().unwrap_or(false) {
        cache_set(&key, st.clone(), PROBE_CACHE_TTL);
    }
    st
}

pub async fn get_live_context(client: &reqwest::Client, cfg: &Value) -> Value {
    crate::engines::get_engine_live_context(client, cfg).await
}

pub(crate) async fn get_strata_live_context_direct(client: &reqwest::Client, cfg: &Value) -> Value {
    let (base, api_key_owned, _, extra_headers) = strata_upstream_resolved(cfg);
    let api_key = api_key_owned.as_deref();
    if base.is_empty() {
        return json!({
            "context_native": Value::Null,
            "context_used": Value::Null,
            "cache_n": Value::Null,
            "prompt_n": Value::Null,
            "completion_tokens": Value::Null,
            "is_processing": false,
            "slot_chat_id": Value::Null,
        });
    }
    let fp = auth_fingerprint(api_key.and_then(effective_api_key), &extra_headers);
    let key = format!("strata_live_ctx|{base}|{fp}");
    if let Some(hit) = cache_get(&key) {
        return hit;
    }
    let status_url = format!("{}/v1/status", base);
    let slots_url = format!("{}/slots", base);
    let ((c_st, st_opt, _), (c_sl, sl_opt, _)) = tokio::join!(
        http_json_with_headers(
            client,
            &status_url,
            reqwest::Method::GET,
            api_key,
            &extra_headers,
            None,
            3.0
        ),
        http_json_with_headers(
            client,
            &slots_url,
            reqwest::Method::GET,
            api_key,
            &extra_headers,
            None,
            3.0
        )
    );

    let mut ctx_native: Option<u64> = None;
    let mut ctx_used: Option<u64> = None;
    let mut cache_n: Option<u64> = None;
    let mut prompt_n: Option<u64> = None;
    let mut completion_tokens: Option<u64> = None;
    let mut is_processing = false;
    let mut slot_chat_id: Option<String> = None;

    if c_st == 200 {
        if let Some(st) = st_opt.as_ref() {
            ctx_native = st["context"]["native"]
                .as_u64()
                .or_else(|| st["cache_max_tokens"].as_u64());
            if let Some(timings) = st.get("last_timings").and_then(|v| v.as_object()) {
                cache_n = timings.get("cache_n").and_then(|v| v.as_u64());
                prompt_n = timings.get("prompt_n").and_then(|v| v.as_u64());
                completion_tokens = timings.get("predicted_n").and_then(|v| v.as_u64());
            }
        }
    }
    if c_sl == 200 {
        if let Some(slots) = sl_opt.as_ref().and_then(|v| v.as_array()) {
            let best_slot = slots
                .iter()
                .find(|s| s["is_processing"].as_bool().unwrap_or(false))
                .or_else(|| slots.first());
            for slot in slots {
                if slot["is_processing"].as_bool() == Some(true) {
                    is_processing = true;
                }
                let np = slot["n_prompt_tokens"]
                    .as_u64()
                    .filter(|&n| n > 0)
                    .or_else(|| slot["next_token"]["n_past"].as_u64().filter(|&n| n > 0))
                    .or_else(|| slot["n_past"].as_u64().filter(|&n| n > 0));
                if let Some(val) = np {
                    if ctx_used.map(|prev| val > prev).unwrap_or(true) {
                        ctx_used = Some(val);
                        if cache_n.is_none() {
                            cache_n = slot["n_prompt_tokens_cache"].as_u64();
                        }
                        slot_chat_id = slot["chat_history"]["chat_id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(String::from);
                    }
                }
            }
            if ctx_native.is_none() {
                ctx_native = best_slot.and_then(|s| s["n_ctx"].as_u64());
            }
        }
    }
    let out = json!({
        "context_native": ctx_native,
        "context_used": ctx_used,
        "cache_n": cache_n,
        "prompt_n": prompt_n,
        "completion_tokens": completion_tokens,
        "is_processing": is_processing,
        "slot_chat_id": slot_chat_id,
    });
    if ctx_native.is_some() {
        cache_set(&key, out.clone(), 2.0);
    }
    out
}

