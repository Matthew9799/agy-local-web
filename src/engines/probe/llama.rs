//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm, openai-compat, gemini). Split from `probe.rs` (v5.20.0); dispatch lives in the parent `engines.rs` module.

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::{json, Value};

use crate::providers::clean_model_display_name;
use crate::strata::{effective_api_key, http_json_with_headers};

use super::super::caps::urlencode_query_value;
use super::super::{
    extract_llama_engine_options, model_matches, parse_reasoning_caps_from_props,
    root_url_from_base, v1_url_from_base,
};
use super::common::{base_status_envelope, finalize_auth_error};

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
