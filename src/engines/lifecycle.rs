//! Model load/unload and live-context telemetry. Split from `engines.rs`
//! (v5.19.0).

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cache::{cache_get, cache_set};
use crate::providers::{clean_model_display_name, get_provider_upstream};
use crate::strata::{effective_api_key, http_json_with_headers};
use crate::util::json_string_map;

use super::probe::{probe_lm_studio, probe_ollama};
use super::{
    auth_error_message, fetch_vllm_metrics_cached, model_matches, probe_llama_cpp,
    root_url_from_base, v1_url_from_base,
};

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
