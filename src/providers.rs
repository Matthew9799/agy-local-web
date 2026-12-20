use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use base64::Engine;
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cache::{cache_get, cache_set};
use crate::config::provider_presets;
use crate::strata;
use crate::util::json_string_map;

static INTERNAL_TOKEN: OnceLock<String> = OnceLock::new();

pub fn internal_proxy_token() -> &'static str {
    INTERNAL_TOKEN.get_or_init(|| {
        let mut b = [0u8; 24];
        OsRng.fill_bytes(&mut b);
        B64U.encode(b)
    })
}

pub fn get_internal_proxy_base_url() -> String {
    let port = std::env::var("PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(8090);
    format!(
        "http://127.0.0.1:{}/internal/llm/{}/v1",
        port,
        internal_proxy_token()
    )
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
    let tb = t.as_bytes();
    let is_gguf = tb.len() >= 5 && tb[tb.len() - 5..].eq_ignore_ascii_case(b".gguf");
    let win_drive = tb.len() >= 3 && tb[0].is_ascii_alphabetic() && tb[1] == b':';
    let looks_like_file_path = t.contains('\\') || t.starts_with('/') || win_drive || is_gguf;
    if !looks_like_file_path {
        return t.to_string();
    }
    let base = t.rsplit(['/', '\\']).next().unwrap_or(t).trim();
    let bb = base.as_bytes();
    if bb.len() > 5 && bb[bb.len() - 5..].eq_ignore_ascii_case(b".gguf") {
        base[..bb.len() - 5].to_string()
    } else {
        base.to_string()
    }
}

pub fn get_provider_upstream(cfg: &Value) -> Value {
    let presets = provider_presets();
    let prov = &cfg["provider"];
    let mut ptype = prov["type"]
        .as_str()
        .unwrap_or("llama_cpp")
        .trim()
        .to_lowercase();
    if presets.get(&ptype).is_none() {
        ptype = "openai_compat".to_string();
    }
    let preset = &presets[&ptype];
    let (base_url, api_key, model) = if ptype == "strata" {
        let fallback_direct = format!(
            "http://{}:{}/v1",
            cfg["desktop"]["host"]
                .as_str()
                .unwrap_or("host.docker.internal"),
            cfg["desktop"]["port"].as_u64().unwrap_or(1234)
        );
        let bu = normalize_v1_base_url(
            prov["base_url"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    cfg["proxy"]["direct_url"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                })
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
        let bu = normalize_v1_base_url(
            prov["base_url"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(def_url),
        );
        let ak = prov["api_key"].as_str().unwrap_or("").to_string();
        let def_m = preset["default_model"].as_str().unwrap_or("auto");
        let mdl = prov["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(def_m)
            .to_string();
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

async fn send_probe_get(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout: Duration,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut r = client
        .get(url)
        .timeout(timeout)
        .header("Accept", "application/json");
    if !api_key.trim().is_empty() && !crate::strata::is_placeholder_api_key(api_key) {
        r = r.bearer_auth(api_key.trim());
    }
    for (k, v) in extra_headers {
        if !k.trim().is_empty() {
            r = r.header(k.as_str(), v.as_str());
        }
    }
    r.send().await
}

struct ProbeAccum {
    models: Vec<String>,
    context_native: Option<u64>,
    auth_error: bool,
    http_status: u16,
    last_err: Option<String>,
}

async fn probe_openai_models(
    client: &reqwest::Client,
    norm_base: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout: Duration,
    acc: &mut ProbeAccum,
) {
    let models_url = if norm_base.ends_with("/v1") {
        format!("{}/models", norm_base)
    } else {
        format!("{}/v1/models", norm_base)
    };
    match send_probe_get(client, &models_url, api_key, extra_headers, timeout).await {
        Ok(resp) => {
            acc.http_status = resp.status().as_u16();
            if acc.http_status == 401 || acc.http_status == 403 {
                acc.auth_error = true;
                acc.last_err = Some(format!(
                    "Authentication rejected (HTTP {})",
                    acc.http_status
                ));
            } else if resp.status().is_success() {
                if let Ok(data) = resp.json::<Value>().await {
                    let arr = data["data"].as_array().or_else(|| data.as_array());
                    if let Some(items) = arr {
                        for item in items {
                            if let Some(mid) = item["id"]
                                .as_str()
                                .or_else(|| item["model"].as_str())
                                .or_else(|| item["name"].as_str())
                            {
                                let clean = clean_model_display_name(mid);
                                if !clean.is_empty() && !acc.models.contains(&clean) {
                                    acc.models.push(clean);
                                }
                            }
                            if acc.context_native.is_none() {
                                let ctx = item["context_length"]
                                    .as_u64()
                                    .or_else(|| item["max_model_len"].as_u64())
                                    .or_else(|| item["meta"]["n_ctx_train"].as_u64());
                                if ctx.unwrap_or(0) > 0 {
                                    acc.context_native = ctx;
                                }
                            }
                        }
                    }
                }
            } else {
                let txt = resp.text().await.unwrap_or_default();
                acc.last_err = Some(format!(
                    "HTTP {}: {}",
                    acc.http_status,
                    txt.chars().take(160).collect::<String>()
                ));
            }
        }
        Err(e) => {
            acc.last_err = Some(e.to_string());
        }
    }
}

async fn probe_llama_cpp_props(
    client: &reqwest::Client,
    root: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout: Duration,
    acc: &mut ProbeAccum,
) {
    if let Ok(pr) = send_probe_get(
        client,
        &format!("{}/props", root),
        api_key,
        extra_headers,
        timeout,
    )
    .await
    {
        if pr.status() == reqwest::StatusCode::OK {
            if let Ok(pdata) = pr.json::<Value>().await {
                if pdata.is_object() {
                    let n_ctx = pdata["default_generation_settings"]["n_ctx"]
                        .as_u64()
                        .or_else(|| pdata["n_ctx"].as_u64());
                    if n_ctx.unwrap_or(0) > 0 {
                        acc.context_native = n_ctx;
                    }
                    if let Some(alias) = pdata["model_alias"]
                        .as_str()
                        .or_else(|| pdata["model_path"].as_str())
                    {
                        let clean = clean_model_display_name(alias);
                        if !clean.is_empty() && !acc.models.contains(&clean) {
                            acc.models.insert(0, clean);
                        }
                    }
                    if acc.http_status == 0 {
                        acc.http_status = 200;
                    }
                }
            }
        }
    }
    if acc.models.is_empty() && acc.http_status != 200 {
        if let Ok(hr) = send_probe_get(
            client,
            &format!("{}/health", root),
            api_key,
            extra_headers,
            timeout,
        )
        .await
        {
            acc.http_status = hr.status().as_u16();
            if acc.http_status == 200 {
                acc.last_err = None;
            }
        }
    }
}

async fn probe_ollama_tags(
    client: &reqwest::Client,
    root: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout: Duration,
    acc: &mut ProbeAccum,
) {
    if let Ok(tr) = send_probe_get(
        client,
        &format!("{}/api/tags", root),
        api_key,
        extra_headers,
        timeout,
    )
    .await
    {
        if tr.status().is_success() {
            acc.http_status = 200;
            acc.last_err = None;
            if let Ok(tdata) = tr.json::<Value>().await {
                if let Some(arr) = tdata["models"].as_array() {
                    for item in arr {
                        if let Some(nm) = item["name"].as_str().or_else(|| item["model"].as_str()) {
                            let clean = clean_model_display_name(nm);
                            if !clean.is_empty() && !acc.models.contains(&clean) {
                                acc.models.push(clean);
                            }
                        }
                    }
                }
            }
        }
    }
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
    let timeout = Duration::from_secs_f64(if timeout_secs.is_finite() {
        timeout_secs.clamp(0.1, 60.0)
    } else {
        5.0
    });
    let root = norm_base.strip_suffix("/v1").unwrap_or(&norm_base);
    let presets = provider_presets();
    let engine_label = presets[&ptype]["label"]
        .as_str()
        .unwrap_or(&ptype)
        .to_string();
    let mut acc = ProbeAccum {
        models: Vec::new(),
        context_native: None,
        auth_error: false,
        http_status: 0,
        last_err: None,
    };

    probe_openai_models(
        client,
        &norm_base,
        api_key,
        extra_headers,
        timeout,
        &mut acc,
    )
    .await;
    if ptype == "llama_cpp" && !acc.auth_error {
        probe_llama_cpp_props(client, root, api_key, extra_headers, timeout, &mut acc).await;
    }
    if (ptype == "ollama" || (ptype != "llama_cpp" && acc.models.is_empty())) && !acc.auth_error {
        probe_ollama_tags(client, root, api_key, extra_headers, timeout, &mut acc).await;
    }
    // A 401/403 means the key was rejected; a 200 from a secondary probe
    // (e.g. public /health) must not mask it. Auth failure is terminal.
    if acc.auth_error {
        acc.http_status = 401;
    }

    let ok = acc.http_status == 200 && !acc.auth_error;
    json!({
        "ok": ok,
        "auth_error": acc.auth_error,
        "http_status": acc.http_status,
        "engine": engine_label,
        "models": acc.models,
        "context_native": acc.context_native,
        "latency_ms": t0.elapsed().as_millis() as u64,
        "error": if ok { Value::Null } else { json!(acc.last_err.unwrap_or_else(|| "Endpoint unreachable".to_string())) },
    })
}

fn gemini_status(up: &Value, gemini_key: &str) -> Value {
    let has_key = !up["api_key"].as_str().unwrap_or("").is_empty() || !gemini_key.is_empty();
    let mdl = up["model"]
        .as_str()
        .filter(|&s| s != "auto")
        .unwrap_or("gemini-2.5-flash");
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
}

async fn openai_compat_status(client: &reqwest::Client, ptype: &str, up: &Value) -> Value {
    let hdrs = json_string_map(&up["extra_headers"]);
    let bu = up["base_url"].as_str().unwrap_or("");
    let ak = up["api_key"].as_str().unwrap_or("");
    let probe = list_provider_models(client, ptype, bu, ak, &hdrs, 3.5).await;
    let ok = probe["ok"].as_bool().unwrap_or(false);
    let (host, port) = strata::extract_url_host_port(bu);
    let models = probe["models"].as_array().cloned().unwrap_or_default();
    let mut detected = up["model"].as_str().unwrap_or("auto").to_string();
    if (detected.is_empty() || detected == "auto") && !models.is_empty() {
        detected = models[0].as_str().unwrap_or("auto").to_string();
    } else {
        detected = clean_model_display_name(&detected);
    }
    let caps = if ok && matches!(ptype, "llama_cpp" | "openai_compat" | "lm_studio") {
        strata::probe_reasoning_capabilities(
            client,
            bu,
            if ak.is_empty() { None } else { Some(ak) },
        )
        .await
    } else {
        strata::empty_reasoning_caps()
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
        "supports_load": ptype == "llama_cpp",
    })
}

pub async fn get_unified_status(client: &reqwest::Client, cfg: &Value, gemini_key: &str) -> Value {
    get_unified_status_impl(client, cfg, gemini_key, false).await
}

/// `force = true` bypasses the (short) status cache and always probes live.
/// The frontend uses this when it previously saw an offline/standby dot so
/// recovery is reflected on the very next poll.
pub async fn get_unified_status_fresh(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
) -> Value {
    get_unified_status_impl(client, cfg, gemini_key, true).await
}

async fn get_unified_status_impl(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
    force: bool,
) -> Value {
    let up = get_provider_upstream(cfg);
    let ptype = up["type"].as_str().unwrap_or("llama_cpp");
    let mut fp = Sha256::new();
    fp.update(up["api_key"].as_str().unwrap_or("").as_bytes());
    fp.update(b"|");
    fp.update(gemini_key.as_bytes());
    fp.update(b"|");
    fp.update(
        serde_json::to_string(&up["extra_headers"])
            .unwrap_or_default()
            .as_bytes(),
    );
    fp.update(b"|");
    fp.update(cfg["strata"]["api_key"].as_str().unwrap_or("").as_bytes());
    fp.update(b"|");
    fp.update(cfg["desktop"]["host"].as_str().unwrap_or("").as_bytes());
    fp.update(b"|");
    fp.update(
        cfg["desktop"]["port"]
            .as_u64()
            .unwrap_or(1234)
            .to_string()
            .as_bytes(),
    );
    fp.update(b"|");
    fp.update(cfg["proxy"]["mode"].as_str().unwrap_or("").as_bytes());
    let fp_hex = hex::encode(fp.finalize());
    let ckey = format!(
        "prov_status:{}|{}|{}|{}",
        ptype,
        up["base_url"].as_str().unwrap_or(""),
        up["model"].as_str().unwrap_or(""),
        &fp_hex[..16]
    );
    if let Some(hit) = cache_get(&ckey) {
        if !force {
            return hit;
        }
        // force=true: fall through to a live probe instead of serving the
        // cached value (used when the UI recovers from offline/standby).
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
        gemini_status(&up, gemini_key)
    } else {
        openai_compat_status(client, ptype, &up).await
    };

    if out["desktop_reachable"].as_bool().unwrap_or(false)
        || out["auth_error"].as_bool().unwrap_or(false)
    {
        cache_set(&ckey, out.clone(), 3.0);
    } else {
        // Negative results (offline) must also be brief-lived AND overridable:
        // cache them just long enough to collapse concurrent polls, never so
        // long that a recovering engine still reads yellow/red.
        cache_set(&ckey, out.clone(), 0.5);
    }
    out
}
