//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm,
//! openai-compat, gemini). Split from `engines.rs` (v5.19.0); dispatch
//! lives in the parent `engines.rs` module.

use std::collections::BTreeMap;
use std::time::Instant;

use regex::Regex;
use serde_json::{json, Value};

use crate::cache::{cache_get, cache_set};
use crate::providers::clean_model_display_name;
use crate::strata::{effective_api_key, http_json_with_headers};

use super::caps::{
    empty_caps_value, heuristic_reasoning_caps_for_model, pick_default_level,
    sort_reasoning_levels, urlencode_query_value,
};
use super::{
    auth_error_message, extract_context_from_openai_item, extract_llama_engine_options,
    fetch_gemini_models_live, fetch_vllm_metrics_cached, gemini_api_base_url, is_local_host,
    model_matches, parse_reasoning_caps_from_props, root_url_from_base, v1_url_from_base,
};

pub(crate) fn base_status_envelope(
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

pub(super) fn finalize_auth_error(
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
pub(super) async fn probe_ollama(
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
pub(super) async fn probe_lm_studio(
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
pub(super) async fn probe_vllm(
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
pub(super) async fn probe_openai_compat(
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

pub(super) async fn probe_gemini(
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
