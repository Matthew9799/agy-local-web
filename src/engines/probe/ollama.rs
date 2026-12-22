//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm, openai-compat, gemini). Split from `probe.rs` (v5.20.0); dispatch lives in the parent `engines.rs` module.

use std::collections::BTreeMap;
use std::time::Instant;

use regex::Regex;
use serde_json::{json, Value};

use crate::cache::{cache_get, cache_set};
use crate::providers::clean_model_display_name;
use crate::strata::{effective_api_key, http_json_with_headers};

use super::super::caps::{
    empty_caps_value, pick_default_level,
    sort_reasoning_levels,
};
use super::common::{base_status_envelope, finalize_auth_error};
use super::super::{
    model_matches, root_url_from_base, v1_url_from_base,
};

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
pub(in crate::engines) async fn probe_ollama(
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
