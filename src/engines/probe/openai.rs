//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm, openai-compat, gemini). Split from `probe.rs` (v5.20.0); dispatch lives in the parent `engines.rs` module.

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::{json, Value};

use crate::providers::clean_model_display_name;
use crate::strata::{effective_api_key, http_json_with_headers};

use super::super::caps::heuristic_reasoning_caps_for_model;
use super::super::{
    extract_context_from_openai_item, is_local_host, model_matches,
    parse_reasoning_caps_from_props, root_url_from_base, v1_url_from_base,
};
use super::common::{base_status_envelope, finalize_auth_error};

#[allow(clippy::too_many_arguments)]
pub(in crate::engines) async fn probe_openai_compat(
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
