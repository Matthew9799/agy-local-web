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
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cache::{cache_get, cache_set};
use crate::config::provider_presets;
use crate::providers::{clean_model_display_name, get_provider_upstream, normalize_v1_base_url};
use crate::strata::{
    effective_api_key, http_json_with_headers, parse_reasoning_levels_from_template,
    template_supports_thinking_toggle,
};
use crate::util::json_string_map;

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

fn empty_caps_value() -> Value {
    json!({
        "reasoning_levels": [],
        "default_reasoning_level": "",
        "native_reasoning_effort": false,
        "reasoning_effort_rejected": [],
        "supports_thinking_toggle": false,
        "capabilities": {},
    })
}

fn sort_reasoning_levels(levels: &mut Vec<String>) {
    levels.sort_by_key(|x| {
        REASONING_ORDER
            .iter()
            .position(|&r| r == x.as_str())
            .unwrap_or(999)
    });
    levels.dedup();
}

fn pick_default_level(levels: &[String], candidate: &str) -> String {
    let cand = candidate.trim().to_lowercase();
    if !cand.is_empty() && (levels.is_empty() || levels.iter().any(|x| x == &cand)) {
        return cand;
    }
    if levels.iter().any(|x| x == "medium") {
        "medium".to_string()
    } else if levels.iter().any(|x| x == "high") {
        "high".to_string()
    } else {
        levels.first().cloned().unwrap_or_default()
    }
}

/// Parse reasoning levels, rejected levels, thinking toggle, and native
/// model capabilities from a `llama-server` `/props` payload.
pub fn parse_reasoning_caps_from_props(props: &Value) -> Value {
    if !props.is_object() {
        return empty_caps_value();
    }
    let ctc = props.get("chat_template_caps").and_then(|v| v.as_object());
    let mut rejected: Vec<String> = ctc
        .and_then(|c| c.get("reasoning_effort_rejected"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    rejected.sort();
    rejected.dedup();

    let mut levels: Vec<String> = Vec::new();
    let mut default_hint = String::new();

    if let Some(arr) = ctc
        .and_then(|c| c.get("reasoning_effort_levels"))
        .and_then(|v| v.as_array())
    {
        for v in arr {
            if let Some(s) = v.as_str() {
                let low = s.trim().to_lowercase();
                if !low.is_empty() && !levels.contains(&low) {
                    levels.push(low);
                }
            }
        }
    }
    if levels.is_empty() {
        if let Some(arr) = props
            .get("reasoning_levels")
            .or_else(|| props.get("reasoning_efforts"))
            .and_then(|v| v.as_array())
        {
            for v in arr {
                if let Some(s) = v.as_str() {
                    let low = s.trim().to_lowercase();
                    if !low.is_empty() && !levels.contains(&low) {
                        levels.push(low);
                    }
                }
            }
            default_hint = props["default_reasoning_level"]
                .as_str()
                .unwrap_or("")
                .to_string();
        }
    }
    let tmpl = props["chat_template"].as_str().unwrap_or("");
    let tmpl_thinking_toggle = template_supports_thinking_toggle(tmpl);
    if levels.is_empty() {
        let (lvls, dl) = parse_reasoning_levels_from_template(tmpl);
        levels = lvls;
        if default_hint.is_empty() {
            default_hint = dl;
        }
    } else if default_hint.is_empty() {
        let (_, dl) = parse_reasoning_levels_from_template(tmpl);
        default_hint = dl;
    }

    if let Some(dgs_eff) = props["default_generation_settings"]["params"]["reasoning_effort"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        default_hint = dgs_eff.to_string();
    } else if let Some(top_def) = props["default_reasoning_level"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        default_hint = top_def.to_string();
    }

    levels.retain(|l| !rejected.contains(l));
    sort_reasoning_levels(&mut levels);
    let has_native_levels = !levels.is_empty();
    let supports_thinking_toggle = tmpl_thinking_toggle;
    let mut capabilities = serde_json::Map::new();
    let modalities = props.get("modalities").and_then(|v| v.as_object());
    if let Some(c) = ctc {
        if let Some(b) = c.get("supports_tools").and_then(|v| v.as_bool()) {
            capabilities.insert("tools".to_string(), json!(b));
        }
        if let Some(b) = c
            .get("supports_parallel_tool_calls")
            .and_then(|v| v.as_bool())
        {
            capabilities.insert("parallel_tool_calls".to_string(), json!(b));
        }
        if let Some(b) = c.get("supports_reasoning_effort").and_then(|v| v.as_bool()) {
            capabilities.insert("reasoning".to_string(), json!(b));
        } else if has_native_levels || supports_thinking_toggle {
            capabilities.insert("reasoning".to_string(), json!(true));
        }
        if let Some(b) = c
            .get("supports_preserve_reasoning")
            .and_then(|v| v.as_bool())
        {
            capabilities.insert("preserve_reasoning".to_string(), json!(b));
        }
        if let Some(b) = c.get("supports_system_role").and_then(|v| v.as_bool()) {
            capabilities.insert("system_role".to_string(), json!(b));
        }
        if let Some(b) = c.get("supports_typed_content").and_then(|v| v.as_bool()) {
            capabilities.insert("typed_content".to_string(), json!(b));
        }
    } else if has_native_levels || supports_thinking_toggle {
        capabilities.insert("reasoning".to_string(), json!(true));
    }
    if let Some(m) = modalities {
        for key in ["vision", "video", "audio"] {
            if let Some(b) = m.get(key).and_then(|v| v.as_bool()) {
                capabilities.insert(key.to_string(), json!(b));
            }
        }
    }
    if !has_native_levels && supports_thinking_toggle {
        levels = vec![
            "off".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ];
    }
    let default_lvl = pick_default_level(&levels, &default_hint);

    json!({
        "reasoning_levels": levels,
        "default_reasoning_level": default_lvl,
        "native_reasoning_effort": has_native_levels,
        "reasoning_effort_rejected": rejected,
        "supports_thinking_toggle": supports_thinking_toggle,
        "capabilities": Value::Object(capabilities),
    })
}

fn heuristic_reasoning_caps_for_model(model: &str, allow_template_toggle: bool) -> Value {
    let low = model.to_ascii_lowercase();
    if ["gpt-5.1", "gpt-5.2", "gpt-5.3", "gpt-5.4"]
        .iter()
        .any(|tok| low.contains(tok))
    {
        return json!({
            "reasoning_levels": ["none", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    if low.contains("gpt-5") || low.contains("gemini-3") {
        return json!({
            "reasoning_levels": ["minimal", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    if low.contains("gemini-2.5") && low.contains("flash") {
        return json!({
            "reasoning_levels": ["off", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    if low.contains("gemini-2.5") && low.contains("pro") {
        return json!({
            "reasoning_levels": ["low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    let toggleable_local = [
        "qwen3",
        "glm-4.5",
        "glm-4.7",
        "glm-5",
        "deepseek-r1",
        "deepseek-reasoner",
    ]
    .iter()
    .any(|tok| low.contains(tok));
    let other_reasoning = [
        "o1",
        "o3",
        "o4",
        "qwq",
        "kimi-k2",
        "minimax-m",
        "gpt-oss",
        "gemma4",
        "gemma-4",
        "phi-4-reasoning",
        "magistral",
        "cogito",
        "claude-3-7",
        "claude-sonnet-4",
        "claude-opus-4",
    ]
    .iter()
    .any(|tok| low.contains(tok));
    if toggleable_local && allow_template_toggle {
        json!({
            "reasoning_levels": ["off", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": true,
            "capabilities": {"reasoning": true},
        })
    } else if toggleable_local || other_reasoning {
        json!({
            "reasoning_levels": ["low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        })
    } else {
        empty_caps_value()
    }
}

fn urlencode_query_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for b in val.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_prometheus_gauge(metrics_text: &str, names: &[&str]) -> Option<f64> {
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

async fn fetch_vllm_metrics_cached(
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

fn model_matches(configured: &str, raw_id: &str, clean_id: &str) -> bool {
    let c = configured.trim();
    if c.is_empty() || c.eq_ignore_ascii_case("auto") {
        return false;
    }
    c.eq_ignore_ascii_case(raw_id) || c.eq_ignore_ascii_case(clean_id)
}

fn extract_llama_engine_options(props: &Value) -> Value {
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

fn extract_context_from_openai_item(item: &Value) -> Option<u64> {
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

fn base_status_envelope(
    ptype: &str,
    label: &str,
    base_url: &str,
    host: String,
    port: u16,
    mac: &str,
    supports_wol: bool,
) -> Value {
    json!({
        "provider_type": ptype,
        "provider_label": label,
        "desktop_reachable": false,
        "auth_error": false,
        "http_status": 0,
        "error": Value::Null,
        "host": host,
        "port": port,
        "mac": mac,
        "engine": label,
        "engine_mode": "unknown",
        "model": "auto",
        "loaded": false,
        "sleeping": false,
        "loading": false,
        "context_native": Value::Null,
        "gpu": Value::Null,
        "vram_used_mib": Value::Null,
        "kv_cache_usage_pct": Value::Null,
        "base_url": base_url,
        "models": [],
        "loaded_models": [],
        "models_detail": [],
        "reasoning_levels": [],
        "default_reasoning_level": "",
        "native_reasoning_effort": false,
        "reasoning_effort_rejected": [],
        "supports_thinking_toggle": false,
        "capabilities": {},
        "engine_options": {},
        "proxies": {},
        "supports_wol": supports_wol,
        "supports_load": false,
        "supports_unload": false,
        "latency_ms": 0,
    })
}

fn finalize_auth_error(
    mut out: Value,
    code: u16,
    had_key: bool,
    label: &str,
    t0: Instant,
) -> Value {
    out["desktop_reachable"] = json!(false);
    out["auth_error"] = json!(true);
    out["http_status"] = json!(code);
    out["loaded"] = json!(false);
    out["error"] = json!(auth_error_message(code, had_key, label));
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn probe_llama_cpp(
    client: &reqwest::Client,
    label: &str,
    base_url: &str,
    configured_model: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
    mac: &str,
    supports_wol: bool,
) -> Value {
    let t0 = Instant::now();
    let norm_v1 = v1_url_from_base(base_url);
    let root = root_url_from_base(&norm_v1);
    let (host, port) = crate::strata::extract_url_host_port(&norm_v1);
    let mut out = base_status_envelope("llama_cpp", label, base_url, host, port, mac, supports_wol);
    let eff_key = effective_api_key(api_key);
    let had_key = eff_key.is_some();

    let (mcode, mjson_opt, mraw) = http_json_with_headers(
        client,
        &format!("{norm_v1}/models"),
        reqwest::Method::GET,
        eff_key,
        extra_headers,
        None,
        timeout_secs,
    )
    .await;
    if mcode == 401 || mcode == 403 {
        return finalize_auth_error(out, mcode, had_key, label, t0);
    }

    let raw_items: Vec<Value> = if mcode == 200 {
        mjson_opt
            .as_ref()
            .and_then(|v| v["data"].as_array().or_else(|| v.as_array()))
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut models: Vec<String> = Vec::new();
    let mut raw_models: Vec<String> = Vec::new();
    let mut loaded_models: Vec<String> = Vec::new();
    let mut loading_models: Vec<String> = Vec::new();
    let mut models_detail: Vec<Value> = Vec::new();
    let mut has_router_status = false;
    let mut matched_ctx: Option<u64> = None;
    let mut first_ctx: Option<u64> = None;
    let mut item_vision = false;

    for item in &raw_items {
        let Some(raw_id) = item["id"]
            .as_str()
            .or_else(|| item["model"].as_str())
            .or_else(|| item["name"].as_str())
        else {
            continue;
        };
        let clean = clean_model_display_name(raw_id);
        if clean.is_empty() {
            continue;
        }
        if !raw_models.contains(&raw_id.to_string()) {
            raw_models.push(raw_id.to_string());
        }
        if !models.contains(&clean) {
            models.push(clean.clone());
        }
        let status_val = item
            .get("status")
            .and_then(|s| s.get("value"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_lowercase());
        if item.get("status").and_then(|s| s.as_object()).is_some() {
            has_router_status = true;
        }
        if let Some(ref sv) = status_val {
            if sv == "loaded" && !loaded_models.contains(&raw_id.to_string()) {
                loaded_models.push(raw_id.to_string());
            } else if sv == "loading" && !loading_models.contains(&raw_id.to_string()) {
                loading_models.push(raw_id.to_string());
            }
        }
        let ctx_runtime = item["meta"]["n_ctx"].as_u64().filter(|&n| n > 0);
        let ctx_train = item["meta"]["n_ctx_train"].as_u64().filter(|&n| n > 0);
        let ctx_best = ctx_runtime.or(ctx_train);
        if first_ctx.is_none() {
            first_ctx = ctx_best;
        }
        if model_matches(configured_model, raw_id, &clean) {
            matched_ctx = ctx_best;
        }
        let in_mods: Vec<String> = item["architecture"]["input_modalities"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_lowercase()))
                    .collect()
            })
            .unwrap_or_default();
        if in_mods.iter().any(|m| m == "image" || m == "vision") {
            item_vision = true;
        }
        models_detail.push(json!({
            "id": clean,
            "raw_id": raw_id,
            "status": status_val,
            "n_ctx": ctx_runtime,
            "n_ctx_train": ctx_train,
            "size_bytes": item["meta"]["size"].as_u64(),
            "ftype": item["meta"]["ftype"].as_str(),
            "input_modalities": in_mods,
        }));
    }

    let mut engine_mode = if has_router_status {
        "router"
    } else {
        "unknown"
    };
    let mut props_code = 0u16;
    let mut props_val = Value::Null;
    let mut http_status = mcode;
    let mut reachable = mcode == 200;
    let mut last_err = if mcode == 200 {
        None
    } else {
        Some(if mcode == 0 {
            mraw.clone()
        } else {
            format!(
                "HTTP {mcode}: {}",
                mraw.chars().take(160).collect::<String>()
            )
        })
    };

    if has_router_status {
        if !loaded_models.is_empty() {
            let target_raw = loaded_models
                .iter()
                .find(|r| model_matches(configured_model, r, &clean_model_display_name(r)))
                .cloned()
                .unwrap_or_else(|| loaded_models[0].clone());
            let props_url = format!(
                "{root}/props?model={}&autoload=false",
                urlencode_query_value(&target_raw)
            );
            let (pc, pv, _) = http_json_with_headers(
                client,
                &props_url,
                reqwest::Method::GET,
                eff_key,
                extra_headers,
                None,
                timeout_secs.min(3.5),
            )
            .await;
            props_code = pc;
            if pc == 401 || pc == 403 {
                return finalize_auth_error(out, pc, had_key, label, t0);
            }
            if pc == 200 {
                if let Some(v) = pv {
                    props_val = v;
                }
            }
        }
    } else {
        let (pc, pv, praw) = http_json_with_headers(
            client,
            &format!("{root}/props"),
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(3.5),
        )
        .await;
        props_code = pc;
        if pc == 401 || pc == 403 {
            return finalize_auth_error(out, pc, had_key, label, t0);
        }
        if pc == 200 {
            let pobj = pv.unwrap_or_else(|| json!({}));
            let is_router_props = pobj["role"]
                .as_str()
                .map(|r| r.eq_ignore_ascii_case("router"))
                .unwrap_or(false);
            engine_mode = if is_router_props { "router" } else { "single" };
            reachable = true;
            http_status = 200;
            last_err = None;
            props_val = pobj;
        } else if mcode == 200 && raw_items.is_empty() && matches!(pc, 400 | 404 | 501) {
            // Model-less llama-server router mode responds 200 {"data":[]} on /v1/models
            // and 400/404 on bare /props.
            engine_mode = "router";
        } else if mcode == 200 {
            engine_mode = "single";
        } else if pc != 0 && last_err.is_none() {
            last_err = Some(format!(
                "HTTP {pc}: {}",
                praw.chars().take(160).collect::<String>()
            ));
        }
    }

    let mut loading = !loading_models.is_empty() && loaded_models.is_empty();
    if !reachable {
        let (hc, hobj, hraw) = http_json_with_headers(
            client,
            &format!("{root}/health"),
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(2.5),
        )
        .await;
        if hc == 200 {
            reachable = true;
            http_status = 200;
            last_err = None;
            if engine_mode == "unknown" {
                engine_mode = if raw_items.is_empty() {
                    "router"
                } else {
                    "single"
                };
            }
        } else if hc == 503
            && (hraw.to_ascii_lowercase().contains("loading")
                || hobj
                    .as_ref()
                    .and_then(|o| o["error"]["message"].as_str())
                    .map(|m| m.to_ascii_lowercase().contains("loading"))
                    .unwrap_or(false))
        {
            reachable = true;
            loading = true;
            http_status = 503;
            last_err = Some("llama-server is loading model…".to_string());
        } else if hc != 0 && http_status == 0 {
            http_status = hc;
        }
    }

    let props_alias = if engine_mode == "router" {
        None
    } else {
        props_val["model_alias"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                props_val["model_path"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("none"))
            })
            .map(clean_model_display_name)
            .filter(|s| !s.is_empty())
    };
    if let Some(ref alias) = props_alias {
        if !models.contains(alias) {
            models.insert(0, alias.clone());
        }
    }

    let sleeping = props_val["is_sleeping"].as_bool().unwrap_or(false);
    let loaded = if engine_mode == "router" {
        !loaded_models.is_empty()
    } else {
        reachable && !sleeping && !loading && (props_code == 200 || !models.is_empty())
    };
    if engine_mode == "single" && loaded && loaded_models.is_empty() && !models.is_empty() {
        loaded_models.push(models[0].clone());
    }

    let ctx_from_props = props_val["default_generation_settings"]["n_ctx"]
        .as_u64()
        .filter(|&n| n > 0)
        .or_else(|| props_val["n_ctx"].as_u64().filter(|&n| n > 0));
    let context_native = ctx_from_props.or(matched_ctx).or(first_ctx);

    let mut caps = parse_reasoning_caps_from_props(&props_val);
    if item_vision {
        if let Some(obj) = caps["capabilities"].as_object_mut() {
            obj.entry("vision".to_string()).or_insert(json!(true));
        }
    }

    // Choose displayed model: in single-model mode prefer the actually served model
    // when configured model is auto/empty or absent from the server's list.
    let clean_cfg = clean_model_display_name(configured_model);
    let active_model = if clean_cfg.is_empty() || clean_cfg.eq_ignore_ascii_case("auto") {
        loaded_models
            .first()
            .map(|s| clean_model_display_name(s))
            .or_else(|| props_alias.clone())
            .or_else(|| models.first().cloned())
            .unwrap_or_else(|| "auto".to_string())
    } else if engine_mode == "single"
        && !models.is_empty()
        && !models.iter().any(|m| m.eq_ignore_ascii_case(&clean_cfg))
    {
        props_alias
            .clone()
            .or_else(|| models.first().cloned())
            .unwrap_or(clean_cfg)
    } else {
        clean_cfg
    };

    out["desktop_reachable"] = json!(reachable);
    out["http_status"] = json!(http_status);
    out["error"] = match (reachable, last_err) {
        (true, _) if !loading => Value::Null,
        (_, Some(e)) => json!(e),
        _ => json!("Endpoint unreachable"),
    };
    out["engine_mode"] = json!(engine_mode);
    out["model"] = json!(active_model);
    out["loaded"] = json!(loaded);
    out["sleeping"] = json!(sleeping);
    out["loading"] = json!(loading);
    out["context_native"] = context_native.map(|v| json!(v)).unwrap_or(Value::Null);
    out["models"] = json!(models);
    out["loaded_models"] = json!(loaded_models
        .iter()
        .map(|s| clean_model_display_name(s))
        .collect::<Vec<_>>());
    out["models_detail"] = json!(models_detail);
    out["reasoning_levels"] = caps["reasoning_levels"].clone();
    out["default_reasoning_level"] = caps["default_reasoning_level"].clone();
    out["native_reasoning_effort"] = caps["native_reasoning_effort"].clone();
    out["reasoning_effort_rejected"] = caps["reasoning_effort_rejected"].clone();
    out["supports_thinking_toggle"] = caps["supports_thinking_toggle"].clone();
    out["capabilities"] = caps["capabilities"].clone();
    out["engine_options"] = extract_llama_engine_options(&props_val);
    out["supports_load"] = json!(true);
    out["supports_unload"] = json!(engine_mode == "router");
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    out
}

async fn fetch_ollama_show_cached(
    client: &reqwest::Client,
    root: &str,
    model: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
) -> Option<Value> {
    let fp = crate::strata::auth_fingerprint(api_key, extra_headers);
    let ckey = format!("ollama_show|{root}|{model}|{fp}");
    if let Some(hit) = cache_get(&ckey) {
        return Some(hit);
    }
    let (code, obj_opt, _) = http_json_with_headers(
        client,
        &format!("{root}/api/show"),
        reqwest::Method::POST,
        api_key,
        extra_headers,
        Some(&json!({"model": model})),
        3.0,
    )
    .await;
    if code == 200 {
        if let Some(obj) = obj_opt {
            cache_set(&ckey, obj.clone(), 60.0);
            return Some(obj);
        }
    }
    None
}

fn parse_ollama_num_ctx(show_val: &Value) -> Option<u64> {
    static RE_NUM_CTX: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    if let Some(params) = show_val["parameters"].as_str() {
        let re = RE_NUM_CTX.get_or_init(|| Regex::new(r"(?im)^\s*num_ctx\s+(\d+)").unwrap());
        if let Some(cap) = re.captures(params) {
            if let Ok(n) = cap[1].parse::<u64>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    if let Some(mi) = show_val["model_info"].as_object() {
        for (k, v) in mi {
            if k.ends_with(".context_length") {
                if let Some(n) = v.as_u64().filter(|&x| x > 0) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn parse_ollama_caps(show_val: &Value) -> Value {
    let mut caps_map = serde_json::Map::new();
    let mut has_thinking = false;
    if let Some(arr) = show_val["capabilities"].as_array() {
        for v in arr {
            if let Some(s) = v.as_str() {
                let low = s.trim().to_lowercase();
                if low == "thinking" {
                    has_thinking = true;
                    caps_map.insert("reasoning".to_string(), json!(true));
                } else {
                    caps_map.insert(low, json!(true));
                }
            }
        }
    }
    let mut levels: Vec<String> = Vec::new();
    let mut default_hint = String::new();
    if let Some(th) = show_val.get("thinking").and_then(|v| v.as_object()) {
        has_thinking = true;
        if let Some(vals) = th.get("values").and_then(|v| v.as_array()) {
            let mut has_bool_false = false;
            let mut has_bool_true = false;
            for item in vals {
                if let Some(s) = item.as_str() {
                    let low = s.trim().to_lowercase();
                    if !low.is_empty() && !levels.contains(&low) {
                        levels.push(low);
                    }
                } else if let Some(b) = item.as_bool() {
                    if b {
                        has_bool_true = true;
                    } else {
                        has_bool_false = true;
                    }
                }
            }
            if levels.is_empty() && (has_bool_true || has_bool_false) {
                levels = if has_bool_false {
                    vec![
                        "none".to_string(),
                        "low".to_string(),
                        "medium".to_string(),
                        "high".to_string(),
                    ]
                } else {
                    vec!["low".to_string(), "medium".to_string(), "high".to_string()]
                };
            }
        }
        if let Some(def_s) = th.get("default").and_then(|v| v.as_str()) {
            default_hint = def_s.to_string();
        } else if th.get("default").and_then(|v| v.as_bool()) == Some(false)
            && levels.iter().any(|l| l == "none")
        {
            default_hint = "none".to_string();
        }
    }
    if levels.is_empty() && has_thinking {
        levels = vec![
            "none".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ];
    }
    sort_reasoning_levels(&mut levels);
    let default_lvl = pick_default_level(&levels, &default_hint);
    json!({
        "reasoning_levels": levels,
        "default_reasoning_level": default_lvl,
        "native_reasoning_effort": !levels.is_empty(),
        "reasoning_effort_rejected": [],
        "supports_thinking_toggle": false,
        "capabilities": Value::Object(caps_map),
    })
}

#[allow(clippy::too_many_arguments)]
async fn probe_ollama(
    client: &reqwest::Client,
    label: &str,
    base_url: &str,
    configured_model: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
    mac: &str,
    supports_wol: bool,
) -> Value {
    let t0 = Instant::now();
    let norm_v1 = v1_url_from_base(base_url);
    let root = root_url_from_base(&norm_v1);
    let (host, port) = crate::strata::extract_url_host_port(&norm_v1);
    let mut out = base_status_envelope("ollama", label, base_url, host, port, mac, supports_wol);
    let eff_key = effective_api_key(api_key);
    let had_key = eff_key.is_some();

    let tags_url = format!("{root}/api/tags");
    let ps_url = format!("{root}/api/ps");
    let ver_url = format!("{root}/api/version");
    let ((tc, tjson, traw), (pc, pjson, _), (vc, vjson, _)) = tokio::join!(
        http_json_with_headers(
            client,
            &tags_url,
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs,
        ),
        http_json_with_headers(
            client,
            &ps_url,
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(3.0),
        ),
        http_json_with_headers(
            client,
            &ver_url,
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(2.5),
        ),
    );
    if tc == 401 || tc == 403 || vc == 401 || vc == 403 {
        let code = if tc == 401 || tc == 403 { tc } else { vc };
        return finalize_auth_error(out, code, had_key, label, t0);
    }

    let mut reachable = tc == 200 || vc == 200;
    let mut models: Vec<String> = Vec::new();
    let mut models_detail: Vec<Value> = Vec::new();
    let mut loaded_models: Vec<String> = Vec::new();
    let mut vram_bytes: u64 = 0;
    let mut ps_ctx: Option<u64> = None;
    let mut ps_expires: Option<String> = None;
    let mut last_err: Option<String> = None;

    if tc == 200 {
        if let Some(arr) = tjson.as_ref().and_then(|v| v["models"].as_array()) {
            for item in arr {
                if let Some(nm) = item["name"].as_str().or_else(|| item["model"].as_str()) {
                    let clean = clean_model_display_name(nm);
                    if !clean.is_empty() && !models.contains(&clean) {
                        models.push(clean.clone());
                    }
                    models_detail.push(json!({
                        "id": clean,
                        "raw_id": nm,
                        "size_bytes": item["size"].as_u64(),
                        "parameter_size": item["details"]["parameter_size"].as_str(),
                        "quantization": item["details"]["quantization_level"].as_str(),
                        "family": item["details"]["family"].as_str(),
                    }));
                }
            }
        }
    }
    if pc == 200 {
        if let Some(arr) = pjson.as_ref().and_then(|v| v["models"].as_array()) {
            for item in arr {
                if let Some(nm) = item["name"].as_str().or_else(|| item["model"].as_str()) {
                    let clean = clean_model_display_name(nm);
                    if !clean.is_empty() && !loaded_models.contains(&clean) {
                        loaded_models.push(clean.clone());
                    }
                    vram_bytes = vram_bytes.saturating_add(item["size_vram"].as_u64().unwrap_or(0));
                    let c_len = item["context_length"].as_u64().filter(|&n| n > 0);
                    if model_matches(configured_model, nm, &clean) || ps_ctx.is_none() {
                        if let Some(cl) = c_len {
                            ps_ctx = Some(cl);
                        }
                        if let Some(exp) = item["expires_at"].as_str().filter(|s| !s.is_empty()) {
                            ps_expires = Some(exp.to_string());
                        }
                    }
                }
            }
        }
    }

    if !reachable {
        let (mc, mjson, mraw) = http_json_with_headers(
            client,
            &format!("{norm_v1}/models"),
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs,
        )
        .await;
        if mc == 401 || mc == 403 {
            return finalize_auth_error(out, mc, had_key, label, t0);
        }
        if mc == 200 {
            reachable = true;
            if let Some(arr) = mjson.as_ref().and_then(|v| v["data"].as_array()) {
                for item in arr {
                    if let Some(id) = item["id"].as_str() {
                        let clean = clean_model_display_name(id);
                        if !clean.is_empty() && !models.contains(&clean) {
                            models.push(clean);
                        }
                    }
                }
            }
        } else {
            last_err = Some(if tc == 0 && mc == 0 {
                traw
            } else {
                format!(
                    "HTTP {}: {}",
                    if mc != 0 { mc } else { tc },
                    mraw.chars().take(160).collect::<String>()
                )
            });
        }
    }

    let clean_cfg = clean_model_display_name(configured_model);
    let target_model = if !clean_cfg.is_empty() && !clean_cfg.eq_ignore_ascii_case("auto") {
        clean_cfg.clone()
    } else {
        loaded_models
            .first()
            .cloned()
            .or_else(|| models.first().cloned())
            .unwrap_or_else(|| "auto".to_string())
    };

    let mut show_ctx: Option<u64> = None;
    let mut caps = empty_caps_value();
    if reachable && tc == 200 && target_model != "auto" && models.iter().any(|m| m == &target_model)
    {
        if let Some(show_val) =
            fetch_ollama_show_cached(client, &root, &target_model, eff_key, extra_headers).await
        {
            show_ctx = parse_ollama_num_ctx(&show_val);
            caps = parse_ollama_caps(&show_val);
        }
    }

    let mut engine_opts = serde_json::Map::new();
    if vc == 200 {
        if let Some(ver) = vjson.as_ref().and_then(|v| v["version"].as_str()) {
            engine_opts.insert("version".to_string(), json!(ver));
        }
    }
    if let Some(exp) = ps_expires {
        engine_opts.insert("expires_at".to_string(), json!(exp));
    }

    out["desktop_reachable"] = json!(reachable);
    out["http_status"] = json!(if reachable { 200 } else { tc });
    out["error"] = if reachable {
        Value::Null
    } else {
        json!(last_err.unwrap_or_else(|| "Endpoint unreachable".to_string()))
    };
    out["engine_mode"] = json!("native");
    out["model"] = json!(target_model);
    out["loaded"] = json!(!loaded_models.is_empty());
    out["context_native"] = ps_ctx.or(show_ctx).map(|v| json!(v)).unwrap_or(Value::Null);
    if vram_bytes > 0 {
        out["vram_used_mib"] = json!(((vram_bytes as f64 / 1_048_576.0) * 10.0).round() / 10.0);
    }
    out["models"] = json!(models);
    out["loaded_models"] = json!(loaded_models);
    out["models_detail"] = json!(models_detail);
    out["reasoning_levels"] = caps["reasoning_levels"].clone();
    out["default_reasoning_level"] = caps["default_reasoning_level"].clone();
    out["native_reasoning_effort"] = caps["native_reasoning_effort"].clone();
    out["supports_thinking_toggle"] = caps["supports_thinking_toggle"].clone();
    out["capabilities"] = caps["capabilities"].clone();
    out["engine_options"] = Value::Object(engine_opts);
    out["supports_load"] = json!(true);
    out["supports_unload"] = json!(true);
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    out
}

#[allow(clippy::too_many_arguments)]
async fn probe_lm_studio(
    client: &reqwest::Client,
    label: &str,
    base_url: &str,
    configured_model: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
    mac: &str,
    supports_wol: bool,
) -> Value {
    let t0 = Instant::now();
    let norm_v1 = v1_url_from_base(base_url);
    let root = root_url_from_base(&norm_v1);
    let (host, port) = crate::strata::extract_url_host_port(&norm_v1);
    let mut out = base_status_envelope("lm_studio", label, base_url, host, port, mac, supports_wol);
    let eff_key = effective_api_key(api_key);
    let had_key = eff_key.is_some();

    // 1. Native v1 REST API (/api/v1/models)
    let (c1, v1_opt, raw1) = http_json_with_headers(
        client,
        &format!("{root}/api/v1/models"),
        reqwest::Method::GET,
        eff_key,
        extra_headers,
        None,
        timeout_secs,
    )
    .await;
    if c1 == 401 || c1 == 403 {
        return finalize_auth_error(out, c1, had_key, label, t0);
    }
    if c1 == 200 {
        if let Some(items) = v1_opt.as_ref().and_then(|v| v["models"].as_array()) {
            let mut models = Vec::new();
            let mut loaded_models = Vec::new();
            let mut loaded_instance_ids = Vec::new();
            let mut models_detail = Vec::new();
            let mut loaded_ctx: Option<u64> = None;
            let mut max_ctx: Option<u64> = None;
            let mut matched_seen = false;
            let mut explicit_reasoning = false;
            let mut explicit_levels: Vec<String> = Vec::new();
            let mut explicit_default = String::new();
            let mut cap_map = serde_json::Map::new();

            for item in items {
                let mtype = item["type"].as_str().unwrap_or("llm").to_lowercase();
                let key = item["key"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .unwrap_or("")
                    .to_string();
                if key.is_empty() {
                    continue;
                }
                let clean = clean_model_display_name(&key);
                let is_chat = mtype != "embedding" && mtype != "embeddings";
                if is_chat && !models.contains(&clean) {
                    models.push(clean.clone());
                }
                let m_max = item["max_context_length"].as_u64().filter(|&n| n > 0);
                let instances = item["loaded_instances"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let is_matched = model_matches(configured_model, &key, &clean);
                let mut inst_ids = Vec::new();
                for inst in &instances {
                    let iid = inst["id"]
                        .as_str()
                        .or_else(|| inst["instance_id"].as_str())
                        .unwrap_or(&key)
                        .to_string();
                    inst_ids.push(iid.clone());
                    if is_chat && !loaded_instance_ids.contains(&iid) {
                        loaded_instance_ids.push(iid.clone());
                    }
                    if is_chat && !loaded_models.contains(&clean) {
                        loaded_models.push(clean.clone());
                    }
                    let ictx = inst["config"]["context_length"].as_u64().filter(|&n| n > 0);
                    if is_chat && (is_matched || loaded_ctx.is_none()) {
                        if let Some(c) = ictx {
                            loaded_ctx = Some(c);
                        }
                    }
                }
                if is_chat && (is_matched || (!matched_seen && max_ctx.is_none())) {
                    if is_matched && !matched_seen {
                        cap_map.clear();
                        explicit_reasoning = false;
                        explicit_levels.clear();
                        explicit_default.clear();
                        matched_seen = true;
                        max_ctx = None;
                    }
                    if let Some(mc) = m_max {
                        max_ctx = Some(mc);
                    }
                    if let Some(co) = item["capabilities"].as_object() {
                        for (ck, cv) in co {
                            if ck == "reasoning" {
                                if let Some(b) = cv.as_bool() {
                                    cap_map.insert(ck.clone(), json!(b));
                                    if b {
                                        explicit_reasoning = true;
                                    }
                                } else if let Some(ro) = cv.as_object() {
                                    cap_map.insert(ck.clone(), json!(true));
                                    explicit_reasoning = true;
                                    if let Some(arr) = ro
                                        .get("allowed_options")
                                        .or_else(|| ro.get("levels"))
                                        .and_then(|v| v.as_array())
                                    {
                                        for lv in arr {
                                            if let Some(s) = lv.as_str() {
                                                let l = s.trim().to_ascii_lowercase();
                                                if !l.is_empty() && !explicit_levels.contains(&l) {
                                                    explicit_levels.push(l);
                                                }
                                            }
                                        }
                                    }
                                    if let Some(def_s) = ro.get("default").and_then(|v| v.as_str())
                                    {
                                        explicit_default = def_s.trim().to_ascii_lowercase();
                                    }
                                }
                            } else {
                                cap_map.insert(ck.clone(), cv.clone());
                                if ck == "trained_for_reasoning" && cv.as_bool() == Some(true) {
                                    explicit_reasoning = true;
                                }
                            }
                        }
                    }
                }
                models_detail.push(json!({
                    "id": clean,
                    "raw_id": key,
                    "display_name": item["display_name"].as_str(),
                    "type": mtype,
                    "size_bytes": item["size_bytes"].as_u64(),
                    "params_string": item["params_string"].as_str(),
                    "quantization": item["quantization"]["name"].as_str(),
                    "max_context_length": m_max,
                    "loaded_instances": inst_ids,
                }));
            }

            let clean_cfg = clean_model_display_name(configured_model);
            let active_model = if !clean_cfg.is_empty() && !clean_cfg.eq_ignore_ascii_case("auto") {
                clean_cfg
            } else {
                loaded_models
                    .first()
                    .cloned()
                    .or_else(|| models.first().cloned())
                    .unwrap_or_else(|| "auto".to_string())
            };
            let caps = if !explicit_levels.is_empty() {
                sort_reasoning_levels(&mut explicit_levels);
                let def_lvl = pick_default_level(&explicit_levels, &explicit_default);
                json!({
                    "reasoning_levels": explicit_levels,
                    "default_reasoning_level": def_lvl,
                    "native_reasoning_effort": true,
                    "reasoning_effort_rejected": [],
                    "supports_thinking_toggle": false,
                    "capabilities": cap_map,
                })
            } else if explicit_reasoning {
                json!({
                    "reasoning_levels": ["low", "medium", "high"],
                    "default_reasoning_level": "medium",
                    "native_reasoning_effort": true,
                    "reasoning_effort_rejected": [],
                    "supports_thinking_toggle": false,
                    "capabilities": cap_map,
                })
            } else {
                let mut h = heuristic_reasoning_caps_for_model(&active_model, false);
                if !cap_map.is_empty() {
                    if let Some(o) = h["capabilities"].as_object_mut() {
                        for (ck, cv) in cap_map {
                            o.insert(ck, cv);
                        }
                    }
                }
                h
            };

            out["desktop_reachable"] = json!(true);
            out["http_status"] = json!(200);
            out["engine_mode"] = json!("v1");
            out["model"] = json!(active_model);
            out["loaded"] = json!(!loaded_models.is_empty());
            out["context_native"] = loaded_ctx
                .or(max_ctx)
                .map(|v| json!(v))
                .unwrap_or(Value::Null);
            out["models"] = json!(models);
            out["loaded_models"] = json!(loaded_models);
            out["models_detail"] = json!(models_detail);
            out["reasoning_levels"] = caps["reasoning_levels"].clone();
            out["default_reasoning_level"] = caps["default_reasoning_level"].clone();
            out["native_reasoning_effort"] = caps["native_reasoning_effort"].clone();
            out["capabilities"] = caps["capabilities"].clone();
            out["engine_options"] = json!({"loaded_instance_ids": loaded_instance_ids});
            out["supports_load"] = json!(true);
            out["supports_unload"] = json!(true);
            out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
            return out;
        }
    }

    // 2. Legacy v0 REST API (/api/v0/models)
    let (c0, v0_opt, _) = http_json_with_headers(
        client,
        &format!("{root}/api/v0/models"),
        reqwest::Method::GET,
        eff_key,
        extra_headers,
        None,
        timeout_secs,
    )
    .await;
    if c0 == 401 || c0 == 403 {
        return finalize_auth_error(out, c0, had_key, label, t0);
    }
    if c0 == 200 {
        if let Some(items) = v0_opt.as_ref().and_then(|v| v["data"].as_array()) {
            let mut models = Vec::new();
            let mut loaded_models = Vec::new();
            let mut models_detail = Vec::new();
            let mut loaded_ctx: Option<u64> = None;
            let mut max_ctx: Option<u64> = None;
            for item in items {
                let Some(id) = item["id"].as_str() else {
                    continue;
                };
                let mtype = item["type"].as_str().unwrap_or("llm").to_lowercase();
                let clean = clean_model_display_name(id);
                let is_chat = mtype != "embedding" && mtype != "embeddings";
                if is_chat && !models.contains(&clean) {
                    models.push(clean.clone());
                }
                let st = item["state"]
                    .as_str()
                    .unwrap_or("not-loaded")
                    .to_lowercase();
                let lctx = item["loaded_context_length"].as_u64().filter(|&n| n > 0);
                let mctx = item["max_context_length"].as_u64().filter(|&n| n > 0);
                if is_chat && st == "loaded" && !loaded_models.contains(&clean) {
                    loaded_models.push(clean.clone());
                }
                let is_matched = model_matches(configured_model, id, &clean);
                if is_chat && (is_matched || loaded_ctx.is_none()) {
                    if let Some(lc) = lctx {
                        loaded_ctx = Some(lc);
                    }
                }
                if is_chat && (is_matched || max_ctx.is_none()) {
                    if let Some(mc) = mctx {
                        max_ctx = Some(mc);
                    }
                }
                models_detail.push(json!({
                    "id": clean,
                    "raw_id": id,
                    "type": mtype,
                    "state": st,
                    "loaded_context_length": lctx,
                    "max_context_length": mctx,
                    "quantization": item["quantization"].as_str(),
                }));
            }
            let clean_cfg = clean_model_display_name(configured_model);
            let active_model = if !clean_cfg.is_empty() && !clean_cfg.eq_ignore_ascii_case("auto") {
                clean_cfg
            } else {
                loaded_models
                    .first()
                    .cloned()
                    .or_else(|| models.first().cloned())
                    .unwrap_or_else(|| "auto".to_string())
            };
            let caps = heuristic_reasoning_caps_for_model(&active_model, false);
            out["desktop_reachable"] = json!(true);
            out["http_status"] = json!(200);
            out["engine_mode"] = json!("v0");
            out["model"] = json!(active_model);
            out["loaded"] = json!(!loaded_models.is_empty());
            out["context_native"] = loaded_ctx
                .or(max_ctx)
                .map(|v| json!(v))
                .unwrap_or(Value::Null);
            out["models"] = json!(models);
            out["loaded_models"] = json!(loaded_models);
            out["models_detail"] = json!(models_detail);
            out["reasoning_levels"] = caps["reasoning_levels"].clone();
            out["default_reasoning_level"] = caps["default_reasoning_level"].clone();
            out["native_reasoning_effort"] = caps["native_reasoning_effort"].clone();
            out["capabilities"] = caps["capabilities"].clone();
            out["supports_load"] = json!(false);
            out["supports_unload"] = json!(false);
            out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
            return out;
        }
    }

    // 3. OpenAI-compatible fallback
    let mut fb = probe_openai_compat(
        client,
        "lm_studio",
        label,
        base_url,
        configured_model,
        api_key,
        extra_headers,
        timeout_secs,
        mac,
        supports_wol,
    )
    .await;
    if fb["desktop_reachable"].as_bool() != Some(true) && !raw1.is_empty() && c1 == 0 {
        fb["error"] = json!(raw1);
    }
    fb
}

#[allow(clippy::too_many_arguments)]
async fn probe_vllm(
    client: &reqwest::Client,
    label: &str,
    base_url: &str,
    configured_model: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
    mac: &str,
    supports_wol: bool,
) -> Value {
    let t0 = Instant::now();
    let norm_v1 = v1_url_from_base(base_url);
    let root = root_url_from_base(&norm_v1);
    let (host, port) = crate::strata::extract_url_host_port(&norm_v1);
    let mut out = base_status_envelope("vllm", label, base_url, host, port, mac, supports_wol);
    let eff_key = effective_api_key(api_key);
    let had_key = eff_key.is_some();

    let models_url = format!("{norm_v1}/models");
    let health_url = format!("{root}/health");
    let sleeping_url = format!("{root}/is_sleeping");
    let ver_url = format!("{root}/version");
    let ((mc, mjson, mraw), (hc, _, _), (sc, sjson, _), (vc, vjson, _)) = tokio::join!(
        http_json_with_headers(
            client,
            &models_url,
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs,
        ),
        http_json_with_headers(
            client,
            &health_url,
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(2.5),
        ),
        http_json_with_headers(
            client,
            &sleeping_url,
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(2.5),
        ),
        http_json_with_headers(
            client,
            &ver_url,
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(2.5),
        ),
    );
    if mc == 401 || mc == 403 {
        return finalize_auth_error(out, mc, had_key, label, t0);
    }

    let mut is_sglang = false;
    let mut sglang_ctx: Option<u64> = None;
    let mut sglang_model: Option<String> = None;
    let mut sglang_code = 0u16;
    if vc != 200 {
        let (sgc, sgjson, _) = http_json_with_headers(
            client,
            &format!("{root}/get_model_info"),
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(2.5),
        )
        .await;
        sglang_code = sgc;
        if sgc == 200 {
            if let Some(info) = sgjson.as_ref() {
                if info.get("model_path").is_some() || info.get("max_total_num_tokens").is_some() {
                    is_sglang = true;
                    sglang_ctx = info["max_total_num_tokens"].as_u64().filter(|&n| n > 0);
                    sglang_model = info["model_path"].as_str().map(clean_model_display_name);
                }
            }
        }
    }

    // vLLM /health returns 200 with an empty body — do not require JSON.
    let reachable = mc == 200 || hc == 200 || sglang_code == 200;
    let mut models: Vec<String> = Vec::new();
    let mut models_detail: Vec<Value> = Vec::new();
    let mut matched_ctx: Option<u64> = None;
    let mut first_ctx: Option<u64> = None;
    if mc == 200 {
        if let Some(arr) = mjson.as_ref().and_then(|v| v["data"].as_array()) {
            for item in arr {
                if let Some(id) = item["id"].as_str() {
                    let clean = clean_model_display_name(id);
                    if !clean.is_empty() && !models.contains(&clean) {
                        models.push(clean.clone());
                    }
                    let ctx = extract_context_from_openai_item(item);
                    if first_ctx.is_none() {
                        first_ctx = ctx;
                    }
                    if model_matches(configured_model, id, &clean) {
                        matched_ctx = ctx;
                    }
                    models_detail.push(json!({
                        "id": clean,
                        "raw_id": id,
                        "max_model_len": item["max_model_len"].as_u64(),
                        "owned_by": item["owned_by"].as_str(),
                    }));
                }
            }
        }
    }
    if models.is_empty() {
        if let Some(sm) = sglang_model.filter(|s| !s.is_empty()) {
            models.push(sm);
        }
    }

    let sleeping = sc == 200
        && sjson
            .as_ref()
            .and_then(|v| v["is_sleeping"].as_bool())
            .unwrap_or(false);
    let sleep_supported = sc == 200 || is_sglang;
    let loaded = reachable && !sleeping && !models.is_empty();
    let loaded_models = if loaded { models.clone() } else { Vec::new() };

    let metrics = if reachable {
        fetch_vllm_metrics_cached(client, &root, eff_key, extra_headers).await
    } else {
        json!({})
    };

    let clean_cfg = clean_model_display_name(configured_model);
    let active_model = if !clean_cfg.is_empty() && !clean_cfg.eq_ignore_ascii_case("auto") {
        clean_cfg
    } else {
        models
            .first()
            .cloned()
            .unwrap_or_else(|| "auto".to_string())
    };
    let caps = heuristic_reasoning_caps_for_model(&active_model, true);

    let mut engine_opts = serde_json::Map::new();
    if vc == 200 {
        if let Some(ver) = vjson.as_ref().and_then(|v| v["version"].as_str()) {
            engine_opts.insert("version".to_string(), json!(ver));
        }
    }
    for k in [
        "num_requests_running",
        "num_requests_waiting",
        "engine_sleep_state",
        "prefix_cache_hit_rate",
    ] {
        if let Some(v) = metrics.get(k).filter(|x| !x.is_null()) {
            engine_opts.insert(k.to_string(), v.clone());
        }
    }

    out["desktop_reachable"] = json!(reachable);
    out["http_status"] = json!(if reachable { 200 } else { mc });
    out["error"] = if reachable {
        Value::Null
    } else {
        json!(if mc == 0 {
            mraw
        } else {
            format!("HTTP {mc}: {}", mraw.chars().take(160).collect::<String>())
        })
    };
    out["engine_mode"] = json!(if is_sglang {
        "sglang"
    } else if sleep_supported {
        "sleep_capable"
    } else {
        "serving"
    });
    out["model"] = json!(active_model);
    out["loaded"] = json!(loaded);
    out["sleeping"] = json!(sleeping);
    out["context_native"] = matched_ctx
        .or(first_ctx)
        .or(sglang_ctx)
        .map(|v| json!(v))
        .unwrap_or(Value::Null);
    out["kv_cache_usage_pct"] = metrics
        .get("kv_cache_usage_pct")
        .cloned()
        .unwrap_or(Value::Null);
    out["models"] = json!(models);
    out["loaded_models"] = json!(loaded_models);
    out["models_detail"] = json!(models_detail);
    out["reasoning_levels"] = caps["reasoning_levels"].clone();
    out["default_reasoning_level"] = caps["default_reasoning_level"].clone();
    out["native_reasoning_effort"] = caps["native_reasoning_effort"].clone();
    out["supports_thinking_toggle"] = caps["supports_thinking_toggle"].clone();
    out["capabilities"] = caps["capabilities"].clone();
    out["engine_options"] = Value::Object(engine_opts);
    out["supports_load"] = json!(sleep_supported);
    out["supports_unload"] = json!(sleep_supported);
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    out
}

#[allow(clippy::too_many_arguments)]
async fn probe_openai_compat(
    client: &reqwest::Client,
    ptype: &str,
    label: &str,
    base_url: &str,
    configured_model: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
    mac: &str,
    supports_wol: bool,
) -> Value {
    let t0 = Instant::now();
    let norm_v1 = v1_url_from_base(base_url);
    let root = root_url_from_base(&norm_v1);
    let (host, port) = crate::strata::extract_url_host_port(&norm_v1);
    let mut out = base_status_envelope(ptype, label, base_url, host, port, mac, supports_wol);
    let eff_key = effective_api_key(api_key);
    let had_key = eff_key.is_some();

    let (mcode, mjson_opt, mraw) = http_json_with_headers(
        client,
        &format!("{norm_v1}/models"),
        reqwest::Method::GET,
        eff_key,
        extra_headers,
        None,
        timeout_secs,
    )
    .await;
    if mcode == 401 || mcode == 403 {
        return finalize_auth_error(out, mcode, had_key, label, t0);
    }

    let reachable = mcode == 200;
    let mut models = Vec::new();
    let mut models_detail = Vec::new();
    let mut matched_ctx: Option<u64> = None;
    let mut first_ctx: Option<u64> = None;
    let mut matched_item_caps: Option<serde_json::Map<String, Value>> = None;
    let mut first_item_caps: Option<serde_json::Map<String, Value>> = None;
    let mut matched_supports_reasoning = false;
    let mut first_supports_reasoning = false;

    if reachable {
        if let Some(arr) = mjson_opt
            .as_ref()
            .and_then(|v| v["data"].as_array().or_else(|| v.as_array()))
        {
            for item in arr {
                if let Some(id) = item["id"]
                    .as_str()
                    .or_else(|| item["model"].as_str())
                    .or_else(|| item["name"].as_str())
                {
                    let clean = clean_model_display_name(id);
                    if !clean.is_empty() && !models.contains(&clean) {
                        models.push(clean.clone());
                    }
                    let ctx = extract_context_from_openai_item(item);
                    let mut icaps = serde_json::Map::new();
                    let mut i_reas = false;
                    if let Some(sp) = item["supported_parameters"].as_array() {
                        for p in sp {
                            if let Some(ps) = p.as_str() {
                                let low = ps.trim().to_ascii_lowercase();
                                if low == "reasoning" || low == "reasoning_effort" {
                                    icaps.insert("reasoning".to_string(), json!(true));
                                    i_reas = true;
                                } else if low == "tools" {
                                    icaps.insert("tools".to_string(), json!(true));
                                }
                            }
                        }
                    }
                    if let Some(mods) = item["architecture"]["input_modalities"].as_array() {
                        if mods.iter().any(|m| {
                            matches!(
                                m.as_str().map(|s| s.to_ascii_lowercase()).as_deref(),
                                Some("image" | "vision")
                            )
                        }) {
                            icaps.insert("vision".to_string(), json!(true));
                        }
                    }
                    if first_ctx.is_none() {
                        first_ctx = ctx;
                    }
                    if first_item_caps.is_none() && !icaps.is_empty() {
                        first_item_caps = Some(icaps.clone());
                        first_supports_reasoning = i_reas;
                    }
                    if model_matches(configured_model, id, &clean) {
                        matched_ctx = ctx;
                        matched_item_caps = Some(icaps);
                        matched_supports_reasoning = i_reas;
                    }
                    models_detail.push(json!({
                        "id": clean,
                        "raw_id": id,
                        "context_length": ctx,
                    }));
                }
            }
        }
    }

    let clean_cfg = clean_model_display_name(configured_model);
    let active_model = if !clean_cfg.is_empty() && !clean_cfg.eq_ignore_ascii_case("auto") {
        clean_cfg
    } else {
        models
            .first()
            .cloned()
            .unwrap_or_else(|| "auto".to_string())
    };

    let local_ep = is_local_host(&norm_v1);
    let mut caps = heuristic_reasoning_caps_for_model(&active_model, local_ep);
    let (item_caps, item_reas) = if matched_item_caps.is_some() {
        (matched_item_caps, matched_supports_reasoning)
    } else {
        (first_item_caps, first_supports_reasoning)
    };
    if item_reas
        && caps["reasoning_levels"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(true)
    {
        caps["reasoning_levels"] = json!(["low", "medium", "high"]);
        caps["default_reasoning_level"] = json!("medium");
        caps["native_reasoning_effort"] = json!(true);
    }
    if let Some(ic) = item_caps {
        if let Some(co) = caps["capabilities"].as_object_mut() {
            for (ck, cv) in ic {
                co.insert(ck, cv);
            }
        }
    }
    let mut ctx_native = matched_ctx.or(first_ctx);
    // Only probe llama.cpp /props on local hosts — never spam remote cloud APIs.
    if reachable && local_ep {
        let (pc, pval, _) = http_json_with_headers(
            client,
            &format!("{root}/props"),
            reqwest::Method::GET,
            eff_key,
            extra_headers,
            None,
            timeout_secs.min(2.0),
        )
        .await;
        if pc == 200 {
            if let Some(pv) = pval {
                let pcaps = parse_reasoning_caps_from_props(&pv);
                if pcaps["native_reasoning_effort"].as_bool() == Some(true)
                    || pcaps["supports_thinking_toggle"].as_bool() == Some(true)
                    || pcaps["capabilities"]
                        .as_object()
                        .map(|m| !m.is_empty())
                        .unwrap_or(false)
                {
                    caps = pcaps;
                }
                if let Some(nctx) = pv["default_generation_settings"]["n_ctx"]
                    .as_u64()
                    .filter(|&n| n > 0)
                {
                    ctx_native = Some(nctx);
                }
            }
        }
    }

    out["desktop_reachable"] = json!(reachable);
    out["http_status"] = json!(mcode);
    out["error"] = if reachable {
        Value::Null
    } else {
        json!(if mcode == 0 {
            mraw
        } else {
            format!(
                "HTTP {mcode}: {}",
                mraw.chars().take(160).collect::<String>()
            )
        })
    };
    out["engine_mode"] = json!(if ptype == "lm_studio" {
        "openai_compat"
    } else {
        ptype
    });
    out["model"] = json!(active_model);
    out["loaded"] = json!(reachable);
    out["loaded_models"] = if reachable && !active_model.is_empty() && active_model != "auto" {
        json!([active_model])
    } else {
        json!([])
    };
    out["context_native"] = ctx_native.map(|v| json!(v)).unwrap_or(Value::Null);
    out["models"] = json!(models);
    out["models_detail"] = json!(models_detail);
    out["reasoning_levels"] = caps["reasoning_levels"].clone();
    out["default_reasoning_level"] = caps["default_reasoning_level"].clone();
    out["native_reasoning_effort"] = caps["native_reasoning_effort"].clone();
    out["reasoning_effort_rejected"] = caps["reasoning_effort_rejected"].clone();
    out["supports_thinking_toggle"] = caps["supports_thinking_toggle"].clone();
    out["capabilities"] = caps["capabilities"].clone();
    out["supports_load"] = json!(false);
    out["supports_unload"] = json!(false);
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    out
}

pub fn gemini_api_base_url() -> String {
    std::env::var("GEMINI_API_BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string())
}

async fn fetch_gemini_models_live(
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

async fn probe_gemini(
    client: &reqwest::Client,
    label: &str,
    configured_model: &str,
    api_key: &str,
    timeout_secs: f64,
    for_test: bool,
) -> Value {
    let t0 = Instant::now();
    let (host, port) = crate::strata::extract_url_host_port(&gemini_api_base_url());
    let mut out = base_status_envelope("gemini", label, "", host, port, "", false);
    out["engine"] = json!("Gemini Cloud");
    out["engine_mode"] = json!("cloud");
    out["reasoning_levels"] = json!(["off", "low", "medium", "high"]);
    out["default_reasoning_level"] = json!("medium");
    out["native_reasoning_effort"] = json!(true);
    out["capabilities"] = json!({"tools": true, "vision": true, "reasoning": true});

    let Some(eff_key) = effective_api_key(api_key) else {
        out["error"] = json!("Gemini API key not configured");
        return out;
    };

    let (code, details, err_opt) =
        fetch_gemini_models_live(client, eff_key, timeout_secs, !for_test).await;
    if matches!(code, 400 | 401 | 403) {
        return finalize_auth_error(out, code, true, "Gemini API", t0);
    }
    let default_models = vec![
        "gemini-2.5-flash".to_string(),
        "gemini-2.5-pro".to_string(),
        "gemini-2.0-flash".to_string(),
    ];
    let (ok, models, models_detail, ctx_native, err_val) = if code == 200 {
        let mnames: Vec<String> = details
            .iter()
            .filter_map(|d| d["id"].as_str().map(String::from))
            .collect();
        let active = if !configured_model.is_empty() && configured_model != "auto" {
            configured_model
        } else {
            mnames
                .first()
                .map(String::as_str)
                .unwrap_or("gemini-2.5-flash")
        };
        let ctx = details
            .iter()
            .find(|d| d["id"].as_str() == Some(active))
            .or_else(|| details.first())
            .and_then(|d| d["input_token_limit"].as_u64())
            .unwrap_or(1_000_000);
        (
            true,
            if mnames.is_empty() {
                default_models
            } else {
                mnames
            },
            details,
            ctx,
            Value::Null,
        )
    } else {
        (
            false,
            default_models,
            Vec::new(),
            1_000_000,
            json!(err_opt.unwrap_or_else(|| "Gemini API unreachable".to_string())),
        )
    };

    let active_model = if !configured_model.is_empty() && configured_model != "auto" {
        configured_model.to_string()
    } else {
        models
            .first()
            .cloned()
            .unwrap_or_else(|| "gemini-2.5-flash".to_string())
    };
    out["desktop_reachable"] = json!(ok);
    out["loaded"] = json!(ok);
    out["http_status"] = json!(code);
    out["error"] = err_val;
    out["model"] = json!(active_model);
    let mlow = active_model.to_ascii_lowercase();
    let explicit_think = models_detail
        .iter()
        .find(|d| d["id"].as_str() == Some(active_model.as_str()))
        .and_then(|d| d["thinking"].as_bool());
    let (g_levels, g_def, g_native, g_reas) = if mlow.starts_with("gemini-3") {
        (
            json!(["minimal", "low", "medium", "high"]),
            json!("medium"),
            true,
            true,
        )
    } else if mlow.starts_with("gemini-2.5-flash") {
        (
            json!(["off", "low", "medium", "high"]),
            json!("medium"),
            true,
            true,
        )
    } else if mlow.starts_with("gemini-2.5-pro") || explicit_think == Some(true) {
        (
            json!(["low", "medium", "high"]),
            json!("medium"),
            true,
            true,
        )
    } else {
        (json!([]), json!(""), false, false)
    };
    out["reasoning_levels"] = g_levels;
    out["default_reasoning_level"] = g_def;
    out["native_reasoning_effort"] = json!(g_native);
    out["capabilities"] = json!({"tools": true, "vision": true, "reasoning": g_reas});
    out["context_native"] = json!(ctx_native);
    out["models"] = json!(models);
    out["loaded_models"] = if ok { json!([active_model]) } else { json!([]) };
    out["models_detail"] = json!(models_detail);
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    out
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

fn resolve_raw_model_id(models_detail: &[Value], wanted: &str) -> Option<String> {
    let w = wanted.trim();
    if !w.is_empty() && !w.eq_ignore_ascii_case("auto") {
        for item in models_detail {
            let raw = item["raw_id"].as_str().unwrap_or("");
            let id = item["id"].as_str().unwrap_or("");
            if raw.eq_ignore_ascii_case(w) || id.eq_ignore_ascii_case(w) {
                return Some(if !raw.is_empty() {
                    raw.to_string()
                } else {
                    id.to_string()
                });
            }
        }
        return Some(w.to_string());
    }
    models_detail
        .iter()
        .find(|d| {
            let t = d["type"].as_str().unwrap_or("llm").to_ascii_lowercase();
            t != "embedding" && t != "embeddings"
        })
        .and_then(|d| {
            d["raw_id"]
                .as_str()
                .or_else(|| d["id"].as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
}

/// Unified model load / wake across all supported engines.
pub async fn load_engine_model(
    client: &reqwest::Client,
    cfg: &Value,
    requested_model: Option<&str>,
    opts: &Value,
) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let bu = up["base_url"].as_str().unwrap_or("");
    let norm_v1 = v1_url_from_base(bu);
    let root = root_url_from_base(&norm_v1);
    let ak = up["api_key"].as_str().unwrap_or("");
    let eff_key = effective_api_key(ak);
    let hdrs = json_string_map(&up["extra_headers"]);
    let cfg_model = up["model"].as_str().unwrap_or("auto");
    let wanted = requested_model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .unwrap_or(cfg_model);

    match ptype {
        "llama_cpp" => {
            let st = probe_llama_cpp(
                client,
                up["label"].as_str().unwrap_or("llama.cpp"),
                bu,
                wanted,
                ak,
                &hdrs,
                5.0,
                "",
                false,
            )
            .await;
            if st["auth_error"].as_bool() == Some(true) {
                return json!({
                    "ok": false,
                    "loaded": false,
                    "http_status": st["http_status"],
                    "error": st["error"],
                });
            }
            if st["desktop_reachable"].as_bool() != Some(true) {
                return json!({
                    "ok": false,
                    "loaded": false,
                    "http_status": st["http_status"],
                    "error": st["error"],
                });
            }
            let mode = st["engine_mode"].as_str().unwrap_or("single");
            if mode == "router" {
                let details = st["models_detail"].as_array().cloned().unwrap_or_default();
                let Some(target) = resolve_raw_model_id(&details, wanted) else {
                    return json!({
                        "ok": false,
                        "loaded": false,
                        "engine_mode": "router",
                        "error": "No models available in llama-server router catalog",
                    });
                };
                if st["loaded_models"]
                    .as_array()
                    .map(|a| {
                        a.iter().any(|x| {
                            x.as_str()
                                .map(|s| model_matches(&target, s, &clean_model_display_name(s)))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false)
                {
                    return json!({
                        "ok": true,
                        "loaded": true,
                        "already_loaded": true,
                        "engine_mode": "router",
                        "model": clean_model_display_name(&target),
                    });
                }
                let (lcode, _, lraw) = http_json_with_headers(
                    client,
                    &format!("{root}/models/load"),
                    reqwest::Method::POST,
                    eff_key,
                    &hdrs,
                    Some(&json!({"model": target})),
                    30.0,
                )
                .await;
                if lcode == 401 || lcode == 403 {
                    return json!({
                        "ok": false,
                        "loaded": false,
                        "http_status": lcode,
                        "error": auth_error_message(lcode, eff_key.is_some(), "llama-server"),
                    });
                }
                if lcode == 404 {
                    return json!({
                        "ok": true,
                        "loaded": st["loaded"],
                        "unsupported": true,
                        "note": "llama-server has no /models/load endpoint",
                    });
                }
                if !(200..300).contains(&lcode) {
                    return json!({
                        "ok": false,
                        "loaded": false,
                        "http_status": lcode,
                        "error": format!("llama-server /models/load failed (HTTP {lcode}): {}", lraw.chars().take(200).collect::<String>()),
                    });
                }
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_secs(120) {
                    let (mc, mjson, _) = http_json_with_headers(
                        client,
                        &format!("{norm_v1}/models"),
                        reqwest::Method::GET,
                        eff_key,
                        &hdrs,
                        None,
                        4.0,
                    )
                    .await;
                    if mc == 401 || mc == 403 {
                        return json!({
                            "ok": false,
                            "loaded": false,
                            "http_status": mc,
                            "engine_mode": "router",
                            "error": auth_error_message(mc, eff_key.is_some(), "llama-server"),
                        });
                    }
                    if mc == 200 {
                        if let Some(arr) = mjson.as_ref().and_then(|v| v["data"].as_array()) {
                            if let Some(item) = arr.iter().find(|it| {
                                let id = it["id"].as_str().unwrap_or("");
                                model_matches(&target, id, &clean_model_display_name(id))
                            }) {
                                let sv = item["status"]["value"].as_str().unwrap_or("");
                                if sv.eq_ignore_ascii_case("loaded") {
                                    return json!({
                                        "ok": true,
                                        "loaded": true,
                                        "engine_mode": "router",
                                        "model": clean_model_display_name(&target),
                                    });
                                }
                                if sv.eq_ignore_ascii_case("failed") {
                                    return json!({
                                        "ok": false,
                                        "loaded": false,
                                        "engine_mode": "router",
                                        "error": format!("llama-server failed to load {target}"),
                                    });
                                }
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                return json!({
                    "ok": false,
                    "loaded": false,
                    "engine_mode": "router",
                    "error": format!("llama-server did not finish loading {target} within 120s"),
                });
            }

            // Single-model mode: wake via non-exempt endpoint if sleeping.
            let sleeping = st["sleeping"].as_bool().unwrap_or(false);
            let mdl = st["model"].as_str().unwrap_or("").to_string();
            if st["loading"].as_bool() == Some(true) {
                return json!({
                    "ok": false,
                    "loaded": false,
                    "loading": true,
                    "engine_mode": "single",
                    "model": mdl,
                    "error": st["error"],
                });
            }
            if !sleeping {
                return json!({
                    "ok": true,
                    "loaded": true,
                    "already_loaded": true,
                    "was_sleeping": false,
                    "engine_mode": "single",
                    "model": mdl,
                });
            }
            let (tcode, _, _) = http_json_with_headers(
                client,
                &format!("{root}/tokenize"),
                reqwest::Method::POST,
                eff_key,
                &hdrs,
                Some(&json!({"content": " "})),
                60.0,
            )
            .await;
            let mut still_sleeping = true;
            if tcode == 200 {
                let (pc, pv, _) = http_json_with_headers(
                    client,
                    &format!("{root}/props"),
                    reqwest::Method::GET,
                    eff_key,
                    &hdrs,
                    None,
                    5.0,
                )
                .await;
                if pc == 200 {
                    still_sleeping = pv
                        .as_ref()
                        .and_then(|p| p["is_sleeping"].as_bool())
                        .unwrap_or(false);
                }
            }
            if matches!(tcode, 404 | 405) || still_sleeping {
                let mut body = json!({
                    "messages": [{"role": "user", "content": "ping"}],
                    "max_tokens": 1,
                    "stream": false,
                });
                if !mdl.is_empty() && mdl != "auto" {
                    body["model"] = json!(mdl);
                }
                let (cc, _, craw) = http_json_with_headers(
                    client,
                    &format!("{norm_v1}/chat/completions"),
                    reqwest::Method::POST,
                    eff_key,
                    &hdrs,
                    Some(&body),
                    60.0,
                )
                .await;
                if (200..300).contains(&cc) {
                    still_sleeping = false;
                } else if tcode != 200 {
                    return json!({
                        "ok": false,
                        "loaded": false,
                        "was_sleeping": true,
                        "http_status": cc,
                        "error": format!("Failed to wake sleeping llama-server (tokenize HTTP {tcode}, chat HTTP {cc}): {}", craw.chars().take(160).collect::<String>()),
                    });
                }
            }
            json!({
                "ok": !still_sleeping,
                "loaded": !still_sleeping,
                "was_sleeping": true,
                "engine_mode": "single",
                "model": mdl,
            })
        }
        "ollama" => {
            let st = probe_ollama(client, "Ollama", bu, wanted, ak, &hdrs, 5.0, "", false).await;
            if st["auth_error"].as_bool() == Some(true)
                || st["desktop_reachable"].as_bool() != Some(true)
            {
                return json!({"ok": false, "loaded": false, "http_status": st["http_status"], "error": st["error"]});
            }
            let details = st["models_detail"].as_array().cloned().unwrap_or_default();
            let Some(target) = resolve_raw_model_id(&details, wanted) else {
                return json!({
                    "ok": false,
                    "loaded": false,
                    "error": "No models installed in Ollama (run `ollama pull <model>` first)",
                });
            };
            let idle_mins = opts["idle_unload_minutes"].as_i64().unwrap_or(30);
            let keep_alive = if idle_mins <= 0 {
                json!("-1")
            } else {
                json!(format!("{idle_mins}m"))
            };
            let (code, _, raw) = http_json_with_headers(
                client,
                &format!("{root}/api/generate"),
                reqwest::Method::POST,
                eff_key,
                &hdrs,
                Some(&json!({"model": target, "prompt": "", "keep_alive": keep_alive})),
                180.0,
            )
            .await;
            if (200..300).contains(&code) {
                json!({"ok": true, "loaded": true, "model": target, "keep_alive": keep_alive})
            } else {
                json!({
                    "ok": false,
                    "loaded": false,
                    "http_status": code,
                    "error": format!("Ollama load failed (HTTP {code}): {}", raw.chars().take(200).collect::<String>()),
                })
            }
        }
        "lm_studio" => {
            let st =
                probe_lm_studio(client, "LM Studio", bu, wanted, ak, &hdrs, 5.0, "", false).await;
            if st["auth_error"].as_bool() == Some(true)
                || st["desktop_reachable"].as_bool() != Some(true)
            {
                return json!({"ok": false, "loaded": false, "http_status": st["http_status"], "error": st["error"]});
            }
            if st["engine_mode"].as_str() != Some("v1") {
                return json!({
                    "ok": true,
                    "loaded": st["loaded"],
                    "unsupported": true,
                    "note": "LM Studio v0 API does not expose /api/v1/models/load; upgrade to LM Studio 0.4+ or rely on JIT loading.",
                });
            }
            let details = st["models_detail"].as_array().cloned().unwrap_or_default();
            let Some(target) = resolve_raw_model_id(&details, wanted) else {
                return json!({
                    "ok": false,
                    "loaded": false,
                    "error": "No models available in LM Studio",
                });
            };
            let mut payload = json!({"model": target});
            if let Some(cl) = opts["context_length"].as_u64().filter(|&n| n > 0) {
                payload["context_length"] = json!(cl);
            }
            let (code, obj, raw) = http_json_with_headers(
                client,
                &format!("{root}/api/v1/models/load"),
                reqwest::Method::POST,
                eff_key,
                &hdrs,
                Some(&payload),
                180.0,
            )
            .await;
            if code == 404 {
                return json!({
                    "ok": true,
                    "loaded": st["loaded"],
                    "unsupported": true,
                    "note": "LM Studio server has no /api/v1/models/load endpoint.",
                });
            }
            if (200..300).contains(&code) {
                json!({
                    "ok": true,
                    "loaded": true,
                    "model": clean_model_display_name(&target),
                    "instance_id": obj.as_ref().and_then(|o| o["instance_id"].as_str()),
                    "result": obj,
                })
            } else {
                json!({
                    "ok": false,
                    "loaded": false,
                    "http_status": code,
                    "error": format!("LM Studio load failed (HTTP {code}): {}", raw.chars().take(200).collect::<String>()),
                })
            }
        }
        "vllm" => {
            let (code, _, raw) = http_json_with_headers(
                client,
                &format!("{root}/wake_up"),
                reqwest::Method::POST,
                eff_key,
                &hdrs,
                None,
                120.0,
            )
            .await;
            if (200..300).contains(&code) {
                return json!({"ok": true, "loaded": true, "engine_mode": "vllm", "model": wanted});
            }
            if code == 404 || code == 405 {
                let (scode, _, sraw) = http_json_with_headers(
                    client,
                    &format!("{root}/resume_memory_occupation"),
                    reqwest::Method::POST,
                    eff_key,
                    &hdrs,
                    Some(&json!({})),
                    120.0,
                )
                .await;
                if (200..300).contains(&scode) {
                    return json!({"ok": true, "loaded": true, "engine_mode": "sglang", "model": wanted});
                }
                if scode == 404 || scode == 405 {
                    return json!({
                        "ok": true,
                        "loaded": true,
                        "unsupported": true,
                        "note": "vLLM/SGLang server does not expose /wake_up or /resume_memory_occupation (enable VLLM_SERVER_DEV_MODE=1 or --enable-memory-saver).",
                    });
                }
                return json!({
                    "ok": false,
                    "loaded": false,
                    "http_status": scode,
                    "error": format!("SGLang resume failed (HTTP {scode}): {}", sraw.chars().take(200).collect::<String>()),
                });
            }
            json!({
                "ok": false,
                "loaded": false,
                "http_status": code,
                "error": format!("vLLM /wake_up failed (HTTP {code}): {}", raw.chars().take(200).collect::<String>()),
            })
        }
        "strata" => {
            let mut load_cfg = cfg.clone();
            if !wanted.is_empty()
                && !wanted.eq_ignore_ascii_case("auto")
                && load_cfg.get("strata").and_then(|v| v.as_object()).is_some()
            {
                load_cfg["strata"]["model"] = json!(wanted);
            }
            match crate::strata::ensure_loaded(client, &load_cfg).await {
                Ok(res) => json!({
                    "ok": true,
                    "loaded": true,
                    "model": res["model"].as_str().or_else(|| res["model"]["id"].as_str()).unwrap_or(wanted),
                    "result": res,
                }),
                Err(e) => json!({"ok": false, "loaded": false, "error": e.to_string()}),
            }
        }
        _ => json!({
            "ok": true,
            "loaded": true,
            "unsupported": true,
            "note": "Remote/API provider manages model loading automatically.",
        }),
    }
}

/// Unified model unload / sleep across all supported engines.
pub async fn unload_engine_model(
    client: &reqwest::Client,
    cfg: &Value,
    requested_model: Option<&str>,
    opts: &Value,
) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let bu = up["base_url"].as_str().unwrap_or("");
    let norm_v1 = v1_url_from_base(bu);
    let root = root_url_from_base(&norm_v1);
    let ak = up["api_key"].as_str().unwrap_or("");
    let eff_key = effective_api_key(ak);
    let hdrs = json_string_map(&up["extra_headers"]);
    let cfg_model = up["model"].as_str().unwrap_or("auto");
    let wanted = requested_model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));

    match ptype {
        "llama_cpp" => {
            let st = probe_llama_cpp(
                client,
                up["label"].as_str().unwrap_or("llama.cpp"),
                bu,
                cfg_model,
                ak,
                &hdrs,
                5.0,
                "",
                false,
            )
            .await;
            if st["auth_error"].as_bool() == Some(true) {
                return json!({"ok": false, "http_status": st["http_status"], "error": st["error"]});
            }
            if st["engine_mode"].as_str() != Some("router") {
                return json!({
                    "ok": true,
                    "http_status": st["http_status"],
                    "unsupported": true,
                    "note": "Single-model llama-server stays resident; use router mode (--models-dir) for dynamic unload or --sleep-idle-seconds for automatic idle sleep.",
                });
            }
            let loaded_raw: Vec<String> = st["models_detail"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter(|d| d["status"].as_str() == Some("loaded"))
                        .filter_map(|d| d["raw_id"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let targets: Vec<String> = if let Some(w) = wanted {
                loaded_raw
                    .iter()
                    .find(|r| model_matches(w, r, &clean_model_display_name(r)))
                    .cloned()
                    .into_iter()
                    .collect()
            } else {
                loaded_raw
            };
            if targets.is_empty() {
                return json!({"ok": true, "unloaded": [], "engine_mode": "router", "note": "No matching loaded models to unload."});
            }
            let mut unloaded = Vec::new();
            let mut errors = Vec::new();
            for m in targets {
                let (code, _, raw) = http_json_with_headers(
                    client,
                    &format!("{root}/models/unload"),
                    reqwest::Method::POST,
                    eff_key,
                    &hdrs,
                    Some(&json!({"model": m})),
                    30.0,
                )
                .await;
                if (200..300).contains(&code) {
                    unloaded.push(clean_model_display_name(&m));
                } else {
                    errors.push(format!(
                        "{m}: HTTP {code} {}",
                        raw.chars().take(100).collect::<String>()
                    ));
                }
            }
            json!({
                "ok": errors.is_empty(),
                "router": true,
                "engine_mode": "router",
                "unloaded": unloaded,
                "error": if errors.is_empty() { Value::Null } else { json!(errors.join("; ")) },
            })
        }
        "ollama" => {
            let (pc, pjson, praw) = http_json_with_headers(
                client,
                &format!("{root}/api/ps"),
                reqwest::Method::GET,
                eff_key,
                &hdrs,
                None,
                5.0,
            )
            .await;
            if pc == 401 || pc == 403 {
                return json!({"ok": false, "http_status": pc, "error": auth_error_message(pc, eff_key.is_some(), "Ollama")});
            }
            if pc != 200 {
                return json!({"ok": false, "http_status": pc, "error": format!("Ollama /api/ps failed (HTTP {pc}): {}", praw.chars().take(200).collect::<String>())});
            }
            let running: Vec<String> = pjson
                .as_ref()
                .and_then(|v| v["models"].as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            m["name"]
                                .as_str()
                                .or_else(|| m["model"].as_str())
                                .map(String::from)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let targets: Vec<String> = if let Some(w) = wanted {
                running
                    .iter()
                    .find(|r| model_matches(w, r, &clean_model_display_name(r)))
                    .cloned()
                    .into_iter()
                    .collect()
            } else {
                running
            };
            if targets.is_empty() {
                return json!({"ok": true, "unloaded": [], "note": "No loaded Ollama models to unload."});
            }
            let mut unloaded = Vec::new();
            let mut errors = Vec::new();
            for m in targets {
                let (code, _, raw) = http_json_with_headers(
                    client,
                    &format!("{root}/api/generate"),
                    reqwest::Method::POST,
                    eff_key,
                    &hdrs,
                    Some(&json!({"model": m, "prompt": "", "keep_alive": 0})),
                    30.0,
                )
                .await;
                if (200..300).contains(&code) {
                    unloaded.push(clean_model_display_name(&m));
                } else {
                    errors.push(format!(
                        "{m}: HTTP {code} {}",
                        raw.chars().take(100).collect::<String>()
                    ));
                }
            }
            json!({
                "ok": errors.is_empty(),
                "unloaded": unloaded,
                "error": if errors.is_empty() { Value::Null } else { json!(errors.join("; ")) },
            })
        }
        "lm_studio" => {
            let st = probe_lm_studio(
                client,
                "LM Studio",
                bu,
                cfg_model,
                ak,
                &hdrs,
                5.0,
                "",
                false,
            )
            .await;
            if st["auth_error"].as_bool() == Some(true) {
                return json!({"ok": false, "http_status": st["http_status"], "error": st["error"]});
            }
            if st["engine_mode"].as_str() != Some("v1") {
                return json!({
                    "ok": true,
                    "unsupported": true,
                    "note": "LM Studio v0 API has no unload endpoint; upgrade to LM Studio 0.4+ to unload instances.",
                });
            }
            let mut instance_ids: Vec<String> = Vec::new();
            if let Some(arr) = st["models_detail"].as_array() {
                for d in arr {
                    let raw = d["raw_id"].as_str().unwrap_or("");
                    let clean = d["id"].as_str().unwrap_or("");
                    if let Some(w) = wanted {
                        if !model_matches(w, raw, clean) {
                            continue;
                        }
                    }
                    if let Some(iids) = d["loaded_instances"].as_array() {
                        for iid in iids.iter().filter_map(|x| x.as_str()) {
                            if !instance_ids.contains(&iid.to_string()) {
                                instance_ids.push(iid.to_string());
                            }
                        }
                    }
                }
            }
            if instance_ids.is_empty() {
                return json!({"ok": true, "unloaded": [], "note": "No loaded LM Studio instances to unload."});
            }
            let mut unloaded = Vec::new();
            let mut errors = Vec::new();
            for iid in instance_ids {
                let (code, _, raw) = http_json_with_headers(
                    client,
                    &format!("{root}/api/v1/models/unload"),
                    reqwest::Method::POST,
                    eff_key,
                    &hdrs,
                    Some(&json!({"instance_id": iid})),
                    30.0,
                )
                .await;
                if code == 404 {
                    return json!({
                        "ok": true,
                        "unsupported": true,
                        "note": "LM Studio server has no /api/v1/models/unload endpoint.",
                    });
                }
                if (200..300).contains(&code) {
                    unloaded.push(iid);
                } else {
                    errors.push(format!(
                        "{iid}: HTTP {code} {}",
                        raw.chars().take(100).collect::<String>()
                    ));
                }
            }
            json!({
                "ok": errors.is_empty(),
                "unloaded": unloaded,
                "error": if errors.is_empty() { Value::Null } else { json!(errors.join("; ")) },
            })
        }
        "vllm" => {
            let level = opts["level"]
                .as_u64()
                .filter(|&l| l == 1 || l == 2)
                .unwrap_or(1);
            let (code, _, raw) = http_json_with_headers(
                client,
                &format!("{root}/sleep?level={level}"),
                reqwest::Method::POST,
                eff_key,
                &hdrs,
                None,
                60.0,
            )
            .await;
            if (200..300).contains(&code) {
                return json!({"ok": true, "sleeping": true, "level": level, "engine_mode": "vllm"});
            }
            if code == 404 || code == 405 {
                let (scode, _, sraw) = http_json_with_headers(
                    client,
                    &format!("{root}/release_memory_occupation"),
                    reqwest::Method::POST,
                    eff_key,
                    &hdrs,
                    Some(&json!({})),
                    60.0,
                )
                .await;
                if (200..300).contains(&scode) {
                    return json!({"ok": true, "sleeping": true, "engine_mode": "sglang"});
                }
                if scode == 404 || scode == 405 {
                    return json!({
                        "ok": true,
                        "unsupported": true,
                        "note": "vLLM/SGLang server does not expose /sleep or /release_memory_occupation (enable VLLM_SERVER_DEV_MODE=1 or --enable-memory-saver).",
                    });
                }
                return json!({
                    "ok": false,
                    "http_status": scode,
                    "error": format!("SGLang release failed (HTTP {scode}): {}", sraw.chars().take(200).collect::<String>()),
                });
            }
            json!({
                "ok": false,
                "http_status": code,
                "error": format!("vLLM /sleep failed (HTTP {code}): {}", raw.chars().take(200).collect::<String>()),
            })
        }
        "strata" => crate::strata::unload_model(client, cfg).await,
        _ => json!({
            "ok": true,
            "unsupported": true,
            "note": "Provider does not support explicit model unloading.",
        }),
    }
}

/// Sleep-safe live context/VRAM/KV-cache telemetry dispatched per active provider.
pub async fn get_engine_live_context(client: &reqwest::Client, cfg: &Value) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let bu = up["base_url"].as_str().unwrap_or("");
    let norm_v1 = v1_url_from_base(bu);
    let root = root_url_from_base(&norm_v1);
    let ak = up["api_key"].as_str().unwrap_or("");
    let eff_key = effective_api_key(ak);
    let hdrs = json_string_map(&up["extra_headers"]);

    let empty = json!({
        "context_native": Value::Null,
        "context_used": Value::Null,
        "cache_n": Value::Null,
        "prompt_n": Value::Null,
        "completion_tokens": Value::Null,
        "is_processing": false,
        "slot_chat_id": Value::Null,
        "kv_cache_usage_pct": Value::Null,
        "vram_used_mib": Value::Null,
        "expires_at": Value::Null,
    });

    if matches!(ptype, "openai_compat" | "gemini") || root.is_empty() {
        return empty;
    }

    let fp = crate::strata::auth_fingerprint(eff_key, &hdrs);
    let ckey = format!("engine_live_ctx|{ptype}|{root}|{fp}");
    if let Some(hit) = cache_get(&ckey) {
        return hit;
    }

    let out = match ptype {
        "strata" => crate::strata::get_strata_live_context_direct(client, cfg).await,
        "llama_cpp" => {
            // Check sleep-safe /props first so we never hit /slots on a sleeping server
            // or a server with endpoint_slots == false or router mode with no loaded models.
            let (pc, pval, _) = http_json_with_headers(
                client,
                &format!("{root}/props"),
                reqwest::Method::GET,
                eff_key,
                &hdrs,
                None,
                2.5,
            )
            .await;
            if pc == 200 {
                if let Some(p) = pval.as_ref() {
                    if p["is_sleeping"].as_bool() == Some(true)
                        || p["endpoint_slots"].as_bool() == Some(false)
                        || p["role"]
                            .as_str()
                            .map(|r| r.eq_ignore_ascii_case("router"))
                            .unwrap_or(false)
                    {
                        let res = json!({
                            "context_native": p["default_generation_settings"]["n_ctx"].as_u64(),
                            "context_used": Value::Null,
                            "cache_n": Value::Null,
                            "prompt_n": Value::Null,
                            "completion_tokens": Value::Null,
                            "is_processing": false,
                            "slot_chat_id": Value::Null,
                            "sleeping": p["is_sleeping"].as_bool().unwrap_or(false),
                        });
                        cache_set(&ckey, res.clone(), 2.0);
                        return res;
                    }
                }
            } else if matches!(pc, 400 | 401 | 403 | 404) {
                return empty;
            }
            let (sc, sl_opt, _) = http_json_with_headers(
                client,
                &format!("{root}/slots"),
                reqwest::Method::GET,
                eff_key,
                &hdrs,
                None,
                2.5,
            )
            .await;
            if pc != 200 && sc != 200 {
                return empty;
            }
            let mut ctx_native = pval
                .as_ref()
                .and_then(|p| p["default_generation_settings"]["n_ctx"].as_u64())
                .filter(|&n| n > 0);
            let mut ctx_used: Option<u64> = None;
            let mut cache_n: Option<u64> = None;
            let mut prompt_n: Option<u64> = None;
            let mut is_processing = false;
            let mut slot_chat_id: Option<String> = None;
            if sc == 200 {
                if let Some(slots) = sl_opt.as_ref().and_then(|v| v.as_array()) {
                    let best = slots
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
                                cache_n = slot["n_prompt_tokens_cache"].as_u64();
                                prompt_n = slot["n_prompt_tokens_processed"].as_u64();
                                slot_chat_id = slot["chat_history"]["chat_id"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(String::from);
                            }
                        }
                    }
                    if ctx_native.is_none() {
                        ctx_native = best.and_then(|s| s["n_ctx"].as_u64()).filter(|&n| n > 0);
                    }
                }
            }
            json!({
                "context_native": ctx_native,
                "context_used": ctx_used,
                "cache_n": cache_n,
                "prompt_n": prompt_n,
                "completion_tokens": Value::Null,
                "is_processing": is_processing,
                "slot_chat_id": slot_chat_id,
            })
        }
        "ollama" => {
            let (pc, pjson, _) = http_json_with_headers(
                client,
                &format!("{root}/api/ps"),
                reqwest::Method::GET,
                eff_key,
                &hdrs,
                None,
                2.5,
            )
            .await;
            if pc != 200 {
                return empty;
            }
            let mut ctx_native: Option<u64> = None;
            let mut vram_bytes: u64 = 0;
            let mut expires_at: Option<String> = None;
            let mut loaded_models: Vec<String> = Vec::new();
            if pc == 200 {
                if let Some(arr) = pjson.as_ref().and_then(|v| v["models"].as_array()) {
                    for m in arr {
                        if let Some(nm) = m["name"].as_str().or_else(|| m["model"].as_str()) {
                            loaded_models.push(clean_model_display_name(nm));
                        }
                        if ctx_native.is_none() {
                            ctx_native = m["context_length"].as_u64().filter(|&n| n > 0);
                        }
                        if expires_at.is_none() {
                            expires_at = m["expires_at"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(String::from);
                        }
                        vram_bytes =
                            vram_bytes.saturating_add(m["size_vram"].as_u64().unwrap_or(0));
                    }
                }
            }
            json!({
                "context_native": ctx_native,
                "context_used": Value::Null,
                "cache_n": Value::Null,
                "prompt_n": Value::Null,
                "completion_tokens": Value::Null,
                "is_processing": false,
                "slot_chat_id": Value::Null,
                "vram_used_mib": if vram_bytes > 0 { json!(((vram_bytes as f64 / 1_048_576.0) * 10.0).round() / 10.0) } else { Value::Null },
                "expires_at": expires_at,
                "loaded_models": loaded_models,
            })
        }
        "lm_studio" => {
            let st = probe_lm_studio(
                client,
                "LM Studio",
                bu,
                up["model"].as_str().unwrap_or("auto"),
                ak,
                &hdrs,
                2.5,
                "",
                false,
            )
            .await;
            if st["desktop_reachable"].as_bool() != Some(true) {
                return empty;
            }
            json!({
                "context_native": st["context_native"].clone(),
                "context_used": Value::Null,
                "cache_n": Value::Null,
                "prompt_n": Value::Null,
                "completion_tokens": Value::Null,
                "is_processing": false,
                "slot_chat_id": Value::Null,
                "loaded_models": st["loaded_models"].clone(),
            })
        }
        "vllm" => {
            let m = fetch_vllm_metrics_cached(client, &root, eff_key, &hdrs).await;
            if m.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                return empty;
            }
            json!({
                "context_native": Value::Null,
                "context_used": Value::Null,
                "cache_n": Value::Null,
                "prompt_n": Value::Null,
                "completion_tokens": Value::Null,
                "is_processing": m["num_requests_running"].as_u64().unwrap_or(0) > 0,
                "slot_chat_id": Value::Null,
                "kv_cache_usage_pct": m["kv_cache_usage_pct"].clone(),
                "num_requests_running": m["num_requests_running"].clone(),
                "num_requests_waiting": m["num_requests_waiting"].clone(),
                "prefix_cache_hit_rate": m["prefix_cache_hit_rate"].clone(),
            })
        }
        _ => empty,
    };

    let has_data = !out["context_native"].is_null()
        || !out["context_used"].is_null()
        || !out["kv_cache_usage_pct"].is_null()
        || !out["num_requests_running"].is_null()
        || !out["vram_used_mib"].is_null()
        || out["is_processing"].as_bool() == Some(true)
        || out["sleeping"].as_bool() == Some(true)
        || out["loaded_models"]
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false);
    if has_data {
        cache_set(&ckey, out.clone(), 2.0);
    }
    out
}
