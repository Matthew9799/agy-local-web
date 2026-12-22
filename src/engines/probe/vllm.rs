//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm, openai-compat, gemini). Split from `probe.rs` (v5.20.0); dispatch lives in the parent `engines.rs` module.

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::{json, Value};

use crate::providers::clean_model_display_name;
use crate::strata::{effective_api_key, http_json_with_headers};

use super::super::caps::heuristic_reasoning_caps_for_model;
use super::super::{
    extract_context_from_openai_item, fetch_vllm_metrics_cached, model_matches, root_url_from_base,
    v1_url_from_base,
};
use super::common::{base_status_envelope, finalize_auth_error};

#[allow(clippy::too_many_arguments)]
pub(in crate::engines) async fn probe_vllm(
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
