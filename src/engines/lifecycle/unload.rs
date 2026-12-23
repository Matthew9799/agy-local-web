//! Model unload / sleep across all supported engines. Split 1:1 from `lifecycle.rs` (v5.22.0).

use serde_json::{json, Value};

use crate::providers::{clean_model_display_name, get_provider_upstream};
use crate::strata::{effective_api_key, http_json_with_headers};
use crate::util::json_string_map;

use super::super::probe::probe_lm_studio;
use super::super::{
    auth_error_message, model_matches, probe_llama_cpp, root_url_from_base, v1_url_from_base,
};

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
