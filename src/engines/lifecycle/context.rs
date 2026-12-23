//! Live-context / VRAM / KV-cache telemetry. Split 1:1 from `lifecycle.rs` (v5.22.0).

use serde_json::{json, Value};

use crate::cache::{cache_get, cache_set};
use crate::providers::{clean_model_display_name, get_provider_upstream};
use crate::strata::{effective_api_key, http_json_with_headers};
use crate::util::json_string_map;

use super::super::probe::probe_lm_studio;
use super::super::{fetch_vllm_metrics_cached, root_url_from_base, v1_url_from_base};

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
