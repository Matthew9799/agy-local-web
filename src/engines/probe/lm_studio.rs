//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm, openai-compat, gemini). Split from `probe.rs` (v5.20.0); dispatch lives in the parent `engines.rs` module.

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::{json, Value};

use crate::providers::clean_model_display_name;
use crate::strata::{effective_api_key, http_json_with_headers};

use super::super::caps::{
    heuristic_reasoning_caps_for_model, pick_default_level, sort_reasoning_levels,
};
use super::super::{model_matches, root_url_from_base, v1_url_from_base};
use super::common::{base_status_envelope, finalize_auth_error};
use super::openai::probe_openai_compat;

#[allow(clippy::too_many_arguments)]
pub(in crate::engines) async fn probe_lm_studio(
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
