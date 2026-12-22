//! Unified multi-engine adapters for LLM discovery, capability detection,
//! sleep-safe health/status polling, lifecycle control (load/wake/unload),
//! and live context/VRAM/KV-cache telemetry.
//!
//! Supported provider types:
//! - `llama_cpp` (single-model mode, `--sleep-idle-seconds`, and router mode)
//! - `ollama` (native `/api/tags`, `/api/ps`, `/api/show`, `/api/version`, `keep_alive`)
//! - `lm_studio` (native v1 `/api/v1/models*`, legacy v0 `/api/v0/models`, OpenAI fallback)
//! - `vllm` (vLLM & SGLang `/health`, `/is_sleeping`, `/sleep`, `/wake_up`, `/metrics`)
//! - `openai_compat` (generic OpenAI-compatible local/cloud endpoints)
//! - `strata` (Niko1221/Strata `/v1/status`, `/v1/load`, `/v1/unload` + llama.cpp fallback)
//! - `gemini` (Google Gemini `v1beta/models` live discovery & `thinkingConfig`)

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cache::{cache_get, cache_set};
use crate::config::provider_presets;
use crate::providers::{clean_model_display_name, get_provider_upstream, normalize_v1_base_url};
use crate::strata::{effective_api_key, http_json_with_headers};
use crate::util::json_string_map;

mod caps;
mod lifecycle;
mod probe;

pub use caps::parse_reasoning_caps_from_props;
pub use lifecycle::{get_engine_live_context, load_engine_model, unload_engine_model};
pub(crate) use probe::probe_llama_cpp;
use probe::{probe_gemini, probe_lm_studio, probe_ollama, probe_openai_compat, probe_vllm};

const REASONING_ORDER: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];

pub fn root_url_from_base(base_url: &str) -> String {
    let u = base_url.trim().trim_end_matches('/');
    u.strip_suffix("/v1").unwrap_or(u).to_string()
}

pub fn v1_url_from_base(base_url: &str) -> String {
    let norm = normalize_v1_base_url(base_url);
    if norm.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = reqwest::Url::parse(&norm) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let p = parsed.path().trim_end_matches('/');
        if p == "/v1" || p.ends_with("/v1") {
            return parsed.as_str().trim_end_matches('/').to_string();
        }
        let next_path = if p.is_empty() {
            "/v1".to_string()
        } else {
            format!("{p}/v1")
        };
        parsed.set_path(&next_path);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    if norm.ends_with("/v1") {
        norm
    } else {
        format!("{norm}/v1")
    }
}

pub fn is_local_host(url: &str) -> bool {
    let t = url.trim();
    if t.is_empty() {
        return false;
    }
    let cand = if t.contains("://") {
        t.to_string()
    } else {
        format!("http://{t}")
    };
    let Ok(parsed) = reqwest::Url::parse(&cand) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip.to_canonical() {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
            IpAddr::V6(v6) => {
                let segs = v6.segments();
                v6.is_loopback() || (segs[0] & 0xfe00) == 0xfc00
            }
        };
    }
    h == "localhost"
        || h == "host.docker.internal"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".lan")
        || !h.contains('.')
}

pub fn auth_error_message(code: u16, had_key: bool, engine: &str) -> String {
    if had_key {
        format!("{engine} rejected the API key (HTTP {code}); check the saved key in Settings")
    } else {
        format!("{engine} requires an API key (HTTP {code}); set one in Settings")
    }
}

pub(super) fn parse_prometheus_gauge(metrics_text: &str, names: &[&str]) -> Option<f64> {
    for line in metrics_text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        for name in names {
            if let Some(rest) = t.strip_prefix(name) {
                let first_char = rest.chars().next();
                if matches!(first_char, Some(' ' | '\t' | '{')) {
                    let val_str = rest.split_whitespace().last()?;
                    if let Ok(v) = val_str.parse::<f64>() {
                        if v.is_finite() {
                            return Some(v);
                        }
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn parse_vllm_metrics(metrics_text: &str) -> Value {
    let kv_frac = parse_prometheus_gauge(
        metrics_text,
        &[
            "vllm:kv_cache_usage_perc",
            "vllm:gpu_cache_usage_perc",
            "sglang:token_usage",
        ],
    );
    let kv_pct = kv_frac.map(|f| ((f * 100.0) * 10.0).round() / 10.0);
    let running = parse_prometheus_gauge(
        metrics_text,
        &["vllm:num_requests_running", "sglang:num_running_reqs"],
    )
    .map(|v| v.max(0.0).round() as u64);
    let waiting = parse_prometheus_gauge(
        metrics_text,
        &["vllm:num_requests_waiting", "sglang:num_queue_reqs"],
    )
    .map(|v| v.max(0.0).round() as u64);
    let sleep_state = parse_prometheus_gauge(metrics_text, &["vllm:engine_sleep_state"])
        .map(|v| v.max(0.0).round() as u64);
    let hits = parse_prometheus_gauge(
        metrics_text,
        &[
            "vllm:prefix_cache_hits_total",
            "vllm:gpu_prefix_cache_hit_rate",
        ],
    );
    let queries = parse_prometheus_gauge(metrics_text, &["vllm:prefix_cache_queries_total"]);
    let prefix_hit_rate = match (hits, queries) {
        (Some(h), Some(q)) if q > 0.0 => Some(((h / q * 100.0) * 10.0).round() / 10.0),
        (Some(h), None) if (0.0..=1.0).contains(&h) => Some(((h * 100.0) * 10.0).round() / 10.0),
        _ => None,
    };
    json!({
        "kv_cache_usage_pct": kv_pct,
        "num_requests_running": running,
        "num_requests_waiting": waiting,
        "engine_sleep_state": sleep_state,
        "prefix_cache_hit_rate": prefix_hit_rate,
    })
}

pub(super) async fn fetch_vllm_metrics_cached(
    client: &reqwest::Client,
    root: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
) -> Value {
    let fp = crate::strata::auth_fingerprint(api_key, extra_headers);
    let ckey = format!("vllm_metrics|{root}|{fp}");
    if let Some(hit) = cache_get(&ckey) {
        return hit;
    }
    let (code, _, raw) = http_json_with_headers(
        client,
        &format!("{root}/metrics"),
        reqwest::Method::GET,
        api_key,
        extra_headers,
        None,
        2.0,
    )
    .await;
    if code == 200 && !raw.trim().is_empty() {
        let parsed = parse_vllm_metrics(&raw);
        cache_set(&ckey, parsed.clone(), 2.0);
        return parsed;
    }
    json!({})
}

pub(super) fn model_matches(configured: &str, raw_id: &str, clean_id: &str) -> bool {
    let c = configured.trim();
    if c.is_empty() || c.eq_ignore_ascii_case("auto") {
        return false;
    }
    c.eq_ignore_ascii_case(raw_id) || c.eq_ignore_ascii_case(clean_id)
}

pub(super) fn extract_llama_engine_options(props: &Value) -> Value {
    let mut opts = serde_json::Map::new();
    if let Some(slots) = props.get("total_slots").and_then(|v| v.as_u64()) {
        opts.insert("total_slots".to_string(), json!(slots));
    }
    if let Some(es) = props.get("endpoint_slots").and_then(|v| v.as_bool()) {
        opts.insert("endpoint_slots".to_string(), json!(es));
    }
    if let Some(bi) = props.get("build_info").and_then(|v| v.as_str()) {
        if !bi.is_empty() {
            opts.insert("build_info".to_string(), json!(bi));
        }
    }
    if let Some(params) = props
        .get("default_generation_settings")
        .and_then(|d| d.get("params"))
        .and_then(|p| p.as_object())
    {
        for key in [
            "temperature",
            "top_p",
            "top_k",
            "min_p",
            "repeat_penalty",
            "reasoning_format",
            "chat_format",
        ] {
            if let Some(v) = params.get(key) {
                opts.insert(key.to_string(), v.clone());
            }
        }
    }
    Value::Object(opts)
}

pub(super) fn extract_context_from_openai_item(item: &Value) -> Option<u64> {
    item["meta"]["n_ctx"]
        .as_u64()
        .filter(|&n| n > 0)
        .or_else(|| item["context_length"].as_u64().filter(|&n| n > 0))
        .or_else(|| item["max_model_len"].as_u64().filter(|&n| n > 0))
        .or_else(|| item["context_window"].as_u64().filter(|&n| n > 0))
        .or_else(|| {
            item["top_provider"]["context_length"]
                .as_u64()
                .filter(|&n| n > 0)
        })
        .or_else(|| item["meta"]["n_ctx_train"].as_u64().filter(|&n| n > 0))
}

pub fn gemini_api_base_url() -> String {
    std::env::var("GEMINI_API_BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string())
}

pub(super) async fn fetch_gemini_models_live(
    _client: &reqwest::Client,
    api_key: &str,
    timeout_secs: f64,
    use_cache: bool,
) -> (u16, Vec<Value>, Option<String>) {
    let mut h = Sha256::new();
    h.update(api_key.as_bytes());
    let fp = hex::encode(h.finalize());
    let ckey = format!("gemini_models|{}|{}", gemini_api_base_url(), &fp[..16]);
    if use_cache {
        if let Some(hit) = cache_get(&ckey) {
            if let Some(arr) = hit["models"].as_array() {
                return (200, arr.clone(), None);
            }
        }
    }
    let url = format!("{}/v1beta/models?pageSize=100", gemini_api_base_url());
    let (validated_url, addrs) =
        match crate::util::validate_outbound_url_resolved_addrs(&url, false, false).await {
            Ok(v) => v,
            Err(e) => return (0, Vec::new(), Some(format!("Blocked outbound URL: {e}"))),
        };
    let host_non_ip = validated_url.host_str().is_some_and(|h| {
        h.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
    });
    if host_non_ip && addrs.is_empty() {
        return (
            0,
            Vec::new(),
            Some("Failed to resolve Gemini API host".to_string()),
        );
    }
    let mut key_hdr = match reqwest::header::HeaderValue::from_str(api_key.trim()) {
        Ok(v) => v,
        Err(_) => {
            return (
                0,
                Vec::new(),
                Some("Invalid Gemini API key header value".to_string()),
            )
        }
    };
    key_hdr.set_sensitive(true);
    let clamped = if timeout_secs.is_finite() {
        timeout_secs.clamp(0.5, 30.0)
    } else {
        5.0
    };
    let pinned = match crate::util::build_pinned_client(
        &validated_url,
        &addrs,
        Duration::from_secs(5),
        Some(Duration::from_secs_f64(clamped)),
    ) {
        Ok(c) => c,
        Err(e) => return (0, Vec::new(), Some(e)),
    };
    let resp = match pinned
        .get(validated_url.as_str())
        .header("x-goog-api-key", key_hdr)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs_f64(clamped))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return (0, Vec::new(), Some(e.without_url().to_string())),
    };
    let code = resp.status().as_u16();
    let raw = crate::util::read_response_text_capped(resp, 4 * 1024 * 1024).await;
    if code != 200 {
        return (
            code,
            Vec::new(),
            Some(format!(
                "Gemini API error (HTTP {code}): {}",
                raw.chars().take(160).collect::<String>()
            )),
        );
    }
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let mut details = Vec::new();
    if let Some(arr) = parsed["models"].as_array() {
        for item in arr {
            let supports_gen = item["supportedGenerationMethods"]
                .as_array()
                .map(|m| m.iter().any(|x| x.as_str() == Some("generateContent")))
                .unwrap_or(false);
            if !supports_gen {
                continue;
            }
            if let Some(name) = item["name"].as_str() {
                let id = name.strip_prefix("models/").unwrap_or(name).to_string();
                details.push(json!({
                    "id": id,
                    "display_name": item["displayName"].as_str(),
                    "input_token_limit": item["inputTokenLimit"].as_u64(),
                    "output_token_limit": item["outputTokenLimit"].as_u64(),
                    "thinking": item["thinking"].as_bool(),
                }));
            }
        }
    }
    let gemini_rank = |id: &str| -> u8 {
        let low = id.to_ascii_lowercase();
        if low.starts_with("gemini-3") {
            0
        } else if low.starts_with("gemini-2.5-pro") {
            1
        } else if low.starts_with("gemini-2.5-flash") {
            2
        } else if low.starts_with("gemini-2.5") {
            3
        } else if low.starts_with("gemini-2.0") {
            4
        } else {
            5
        }
    };
    details.sort_by(|a, b| {
        let ia = a["id"].as_str().unwrap_or("");
        let ib = b["id"].as_str().unwrap_or("");
        gemini_rank(ia)
            .cmp(&gemini_rank(ib))
            .then_with(|| ia.cmp(ib))
    });
    if use_cache {
        cache_set(&ckey, json!({"models": details}), 300.0);
    }
    (200, details, None)
}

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
