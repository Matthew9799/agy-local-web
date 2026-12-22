//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm, openai-compat, gemini). Split from `probe.rs` (v5.20.0); dispatch lives in the parent `engines.rs` module.

use std::time::Instant;

use serde_json::{json, Value};

use crate::strata::effective_api_key;

use super::super::{fetch_gemini_models_live, gemini_api_base_url};
use super::common::{base_status_envelope, finalize_auth_error};

#[allow(clippy::too_many_arguments)]
pub(in crate::engines) async fn probe_gemini(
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
