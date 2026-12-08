use crate::cache::{cache_get, cache_set};
use crate::config::provider_presets;
use crate::strata;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use base64::Engine;
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static INTERNAL_TOKEN: OnceLock<String> = OnceLock::new();

pub fn internal_proxy_token() -> &'static str {
    INTERNAL_TOKEN.get_or_init(|| {
        let mut b = [0u8; 24];
        OsRng.fill_bytes(&mut b);
        B64U.encode(b)
    })
}

pub fn get_internal_proxy_base_url() -> String {
    let port = std::env::var("PORT").unwrap_or_else(|_| "8090".to_string());
    format!("http://127.0.0.1:{}/internal/llm/{}/v1", port, internal_proxy_token())
}

pub fn normalize_v1_base_url(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    if u.is_empty() {
        return String::new();
    }
    if !u.contains("://") {
        format!("http://{}", u)
    } else {
        u.to_string()
    }
}

pub fn clean_model_display_name(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let looks_like_file_path = t.contains('\\')
        || t.starts_with('/')
        || (t.len() >= 3 && t.as_bytes()[1] == b':')
        || t.to_lowercase().ends_with(".gguf");
    if !looks_like_file_path {
        return t.to_string();
    }
    let base = t.rsplit(['/', '\\']).next().unwrap_or(t).trim();
    if base.to_lowercase().ends_with(".gguf") && base.len() > 5 {
        base[..base.len() - 5].to_string()
    } else {
        base.to_string()
    }
}

pub fn get_provider_upstream(cfg: &Value) -> Value {
    let presets = provider_presets();
    let prov = &cfg["provider"];
    let mut ptype = prov["type"].as_str().unwrap_or("llama_cpp").trim().to_lowercase();
    if presets.get(&ptype).is_none() {
        ptype = "openai_compat".to_string();
    }
    let preset = &presets[&ptype];
    let (base_url, api_key, model) = if ptype == "strata" {
        let fallback_direct = format!(
            "http://{}:{}/v1",
            cfg["desktop"]["host"].as_str().unwrap_or("host.docker.internal"),
            cfg["desktop"]["port"].as_u64().unwrap_or(1234)
        );
        let bu = normalize_v1_base_url(
            prov["base_url"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| cfg["proxy"]["direct_url"].as_str().filter(|s| !s.is_empty()))
                .unwrap_or(&fallback_direct),
        );
        let ak = prov["api_key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| cfg["strata"]["api_key"].as_str())
            .unwrap_or("")
            .to_string();
        let mdl = prov["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| cfg["strata"]["model"].as_str())
            .unwrap_or("auto")
            .to_string();
        (bu, ak, mdl)
    } else {
        let def_url = preset["default_base_url"].as_str().unwrap_or("");
        let bu = normalize_v1_base_url(prov["base_url"].as_str().filter(|s| !s.is_empty()).unwrap_or(def_url));
        let ak = prov["api_key"].as_str().unwrap_or("").to_string();
        let def_m = preset["default_model"].as_str().unwrap_or("auto");
        let mdl = prov["model"].as_str().filter(|s| !s.is_empty()).unwrap_or(def_m).to_string();
        (bu, ak, mdl)
    };
    let extra_headers = if prov["extra_headers"].is_object() {
        prov["extra_headers"].clone()
    } else {
        json!({})
    };
    json!({
        "type": ptype,
        "label": preset["label"],
        "base_url": base_url,
        "api_key": api_key,
        "model": model,
        "extra_headers": extra_headers,
    })
}

pub async fn list_provider_models(
    client: &reqwest::Client,
    provider_type: &str,
    base_url: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
) -> Value {
    let t0 = Instant::now();
    let ptype = provider_type.trim().to_lowercase();
    if ptype == "gemini" {
        return json!({
            "ok": !api_key.trim().is_empty(),
            "models": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-2.0-flash"],
            "context_native": 1000000,
            "latency_ms": t0.elapsed().as_millis() as u64,
            "error": if api_key.trim().is_empty() { Value::String("GEMINI_API_KEY is not configured.".to_string()) } else { Value::Null },
        });
    }

    let norm_base = normalize_v1_base_url(base_url);
    if norm_base.is_empty() {
        return json!({"ok": false, "models": [], "error": "Base URL is required.", "latency_ms": 0});
    }
    let root = norm_base.strip_suffix("/v1").unwrap_or(&norm_base);
    let presets = provider_presets();
    let engine_label = presets[&ptype]["label"].as_str().unwrap_or(&ptype).to_string();
    let mut models: Vec<String> = Vec::new();
    let mut context_native: Option<u64> = None;
    let mut auth_error = false;
    let mut http_status = 0u16;
    let mut last_err: Option<String> = None;

    let build_req = |url: String| {
        let mut r = client
            .get(&url)
            .timeout(Duration::from_secs_f64(timeout_secs))
            .header("Accept", "application/json");
        if !api_key.trim().is_empty() {
            r = r.bearer_auth(api_key.trim());
        }
        for (k, v) in extra_headers {
            if !k.trim().is_empty() {
                r = r.header(k.as_str(), v.as_str());
            }
        }
        r.send()
    };

    // 1. GET /models
    let models_url = if norm_base.ends_with("/v1") {
        format!("{}/models", norm_base)
    } else {
        format!("{}/v1/models", norm_base)
    };
    match build_req(models_url).await {
        Ok(resp) => {
            http_status = resp.status().as_u16();
            if http_status == 401 || http_status == 403 {
                auth_error = true;
                last_err = Some(format!("Authentication rejected (HTTP {})", http_status));
            } else if resp.status().is_success() {
                if let Ok(data) = resp.json::<Value>().await {
                    let arr = data["data"].as_array().or_else(|| data.as_array());
                    if let Some(items) = arr {
                        for item in items {
                            if let Some(mid) = item["id"].as_str().or_else(|| item["model"].as_str()).or_else(|| item["name"].as_str()) {
                                let clean = clean_model_display_name(mid);
                                if !clean.is_empty() && !models.contains(&clean) {
                                    models.push(clean);
                                }
                            }
                            if context_native.is_none() {
                                let ctx = item["context_length"]
                                    .as_u64()
                                    .or_else(|| item["max_model_len"].as_u64())
                                    .or_else(|| item["meta"]["n_ctx_train"].as_u64());
                                if ctx.unwrap_or(0) > 0 {
                                    context_native = ctx;
                                }
                            }
                        }
                    }
                }
            } else {
                let txt = resp.text().await.unwrap_or_default();
                last_err = Some(format!("HTTP {}: {}", http_status, txt.chars().take(160).collect::<String>()));
            }
        }
        Err(e) => {
            last_err = Some(e.to_string());
        }
    }

    // 2. llama.cpp /props
    if (ptype == "llama_cpp" || ptype == "openai_compat" || models.is_empty()) && !auth_error {
        if let Ok(pr) = build_req(format!("{}/props", root)).await {
            if pr.status().is_success() {
                if let Ok(pdata) = pr.json::<Value>().await {
                    let n_ctx = pdata["default_generation_settings"]["n_ctx"].as_u64().or_else(|| pdata["n_ctx"].as_u64());
                    if n_ctx.unwrap_or(0) > 0 {
                        context_native = n_ctx;
                    }
                    if let Some(alias) = pdata["model_alias"].as_str().or_else(|| pdata["model_path"].as_str()) {
                        let clean = clean_model_display_name(alias);
                        if !clean.is_empty() && !models.contains(&clean) {
                            models.insert(0, clean);
                        }
                    }
                    if http_status == 0 {
                        http_status = 200;
                    }
                }
            }
        }
        if models.is_empty() && http_status != 200 {
            if let Ok(hr) = build_req(format!("{}/health", root)).await {
                http_status = hr.status().as_u16();
                if http_status == 200 {
                    last_err = None;
                }
            }
        }
    }

    // 3. Ollama /api/tags fallback
    if (ptype == "ollama" || models.is_empty()) && !auth_error {
        if let Ok(tr) = build_req(format!("{}/api/tags", root)).await {
            if tr.status().is_success() {
                http_status = 200;
                last_err = None;
                if let Ok(tdata) = tr.json::<Value>().await {
                    if let Some(arr) = tdata["models"].as_array() {
                        for item in arr {
                            if let Some(nm) = item["name"].as_str().or_else(|| item["model"].as_str()) {
                                let clean = clean_model_display_name(nm);
                                if !clean.is_empty() && !models.contains(&clean) {
                                    models.push(clean);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let ok = http_status == 200 && !auth_error;
    json!({
        "ok": ok,
        "auth_error": auth_error,
        "http_status": http_status,
        "engine": engine_label,
        "models": models,
        "context_native": context_native,
        "latency_ms": t0.elapsed().as_millis() as u64,
        "error": if ok { Value::Null } else { json!(last_err.unwrap_or_else(|| "Endpoint unreachable".to_string())) },
    })
}

fn parse_host_port(url: &str) -> (String, u16) {
    let is_https = url.trim().starts_with("https://");
    let rest = url.trim().trim_start_matches("http://").trim_start_matches("https://");
    let hp = rest.split('/').next().unwrap_or("");
    if let Some((h, p)) = hp.rsplit_once(':') {
        if let Ok(pn) = p.parse::<u16>() {
            return (h.to_string(), pn);
        }
    }
    (hp.to_string(), if is_https { 443 } else { 80 })
}

pub async fn get_unified_status(client: &reqwest::Client, cfg: &Value, gemini_key: &str) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let ckey = format!("prov_status:{}|{}|{}", ptype, up["base_url"].as_str().unwrap_or(""), up["model"].as_str().unwrap_or(""));
    if let Some(hit) = cache_get(&ckey) {
        return hit;
    }

    let out = if ptype == "strata" {
        let mut st = strata::get_full_status(client, cfg, false).await;
        st["provider_type"] = json!("strata");
        st["provider_label"] = json!("Strata Engine");
        st["base_url"] = up["base_url"].clone();
        st["supports_wol"] = json!(true);
        st["supports_load"] = json!(true);
        if let Some(m) = st["model"].as_str().filter(|s| !s.is_empty()) {
            st["models"] = json!([clean_model_display_name(m)]);
        } else {
            st["models"] = json!([]);
        }
        st
    } else if ptype == "gemini" {
        let has_key = !up["api_key"].as_str().unwrap_or("").is_empty() || !gemini_key.is_empty();
        let mdl = up["model"].as_str().filter(|&s| s != "auto").unwrap_or("gemini-2.5-flash");
        json!({
            "provider_type": "gemini",
            "provider_label": "Google Gemini Cloud",
            "desktop_reachable": has_key,
            "auth_error": false,
            "http_status": if has_key { 200 } else { 0 },
            "error": if has_key { Value::Null } else { json!("Gemini API key not configured") },
            "host": "generativelanguage.googleapis.com",
            "port": 443,
            "mac": "",
            "engine": "Gemini Cloud",
            "model": mdl,
            "loaded": has_key,
            "context_native": 1000000,
            "gpu": Value::Null,
            "base_url": "",
            "models": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-2.0-flash"],
            "reasoning_levels": ["off", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "proxies": {},
            "supports_wol": false,
            "supports_load": false,
        })
    } else {
        let mut hdrs = BTreeMap::new();
        if let Some(obj) = up["extra_headers"].as_object() {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    hdrs.insert(k.clone(), s.to_string());
                }
            }
        }
        let bu = up["base_url"].as_str().unwrap_or("");
        let ak = up["api_key"].as_str().unwrap_or("");
        let probe = list_provider_models(client, ptype, bu, ak, &hdrs, 3.5).await;
        let ok = probe["ok"].as_bool().unwrap_or(false);
        let (host, port) = parse_host_port(bu);
        let models = probe["models"].as_array().cloned().unwrap_or_default();
        let mut detected = up["model"].as_str().unwrap_or("auto").to_string();
        if (detected.is_empty() || detected == "auto") && !models.is_empty() {
            detected = models[0].as_str().unwrap_or("auto").to_string();
        } else {
            detected = clean_model_display_name(&detected);
        }
        let caps = if ok && matches!(ptype, "llama_cpp" | "openai_compat" | "lm_studio") {
            strata::probe_reasoning_capabilities(client, bu, if ak.is_empty() { None } else { Some(ak) }).await
        } else {
            json!({"reasoning_levels": [], "default_reasoning_level": "", "native_reasoning_effort": false})
        };
        json!({
            "provider_type": ptype,
            "provider_label": up["label"],
            "desktop_reachable": ok,
            "auth_error": probe["auth_error"],
            "http_status": probe["http_status"],
            "error": probe["error"],
            "host": host,
            "port": port,
            "mac": "",
            "engine": up["label"],
            "model": if detected.is_empty() { "auto".to_string() } else { detected },
            "loaded": ok,
            "context_native": probe["context_native"],
            "gpu": Value::Null,
            "base_url": bu,
            "models": models,
            "reasoning_levels": caps["reasoning_levels"],
            "default_reasoning_level": caps["default_reasoning_level"],
            "native_reasoning_effort": caps["native_reasoning_effort"],
            "latency_ms": probe["latency_ms"],
            "proxies": {},
            "supports_wol": false,
            "supports_load": false,
        })
    };

    cache_set(&ckey, out.clone(), 3.0);
    out
}
