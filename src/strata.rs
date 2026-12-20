use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};

use crate::cache::{cache_delete, cache_get, cache_set};

const REASONING_ORDER: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];
const PROBE_CACHE_TTL: f64 = 3.0;

pub fn strata_base_url(cfg: &Value) -> String {
    let host = cfg["desktop"]["host"]
        .as_str()
        .unwrap_or("host.docker.internal");
    let port = cfg["desktop"]["port"].as_u64().unwrap_or(1234);
    format!("http://{}:{}", host, port)
}

fn probe_key(cfg: &Value, kind: &str) -> String {
    format!(
        "strata_probe:{}|{}:{}|{}",
        kind,
        cfg["desktop"]["host"]
            .as_str()
            .unwrap_or("host.docker.internal"),
        cfg["desktop"]["port"].as_u64().unwrap_or(1234),
        cfg["proxy"]["mode"].as_str().unwrap_or("auto")
    )
}

pub fn probe_clear() {
    for prefix in [
        "strata_probe:",
        "strata_live_ctx|",
        "engine_live_ctx|",
        "reasoning_caps|",
        "prov_status:",
        "ollama_show|",
        "gemini_models|",
        "vllm_metrics|",
        "llama_slot_save_cap|",
    ] {
        cache_delete(prefix);
    }
}

pub fn parse_reasoning_levels_from_template(chat_template: &str) -> (Vec<String>, String) {
    if chat_template.trim().is_empty() {
        return (Vec::new(), String::new());
    }
    static RE_IN: OnceLock<Regex> = OnceLock::new();
    static RE_MAP: OnceLock<Regex> = OnceLock::new();
    static RE_TOK: OnceLock<Regex> = OnceLock::new();
    static RE_SUP: OnceLock<Regex> = OnceLock::new();
    static RE_DEF1: OnceLock<Regex> = OnceLock::new();
    static RE_DEF2: OnceLock<Regex> = OnceLock::new();

    let re_in = RE_IN.get_or_init(|| {
        Regex::new(r"(?i)reasoning_effort\s+(?:not\s+)?in\s*[\(\[]\s*([^\)\]]+)[\)\]]").unwrap()
    });
    let re_map = RE_MAP.get_or_init(|| {
        Regex::new(r"(?i)reasoning_effort(?:_map|_budget|_levels)?\s*=\s*\{([^}]+)\}").unwrap()
    });
    let re_tok = RE_TOK.get_or_init(|| Regex::new(r#"['"]([a-zA-Z0-9_-]+)['"]"#).unwrap());
    let re_sup = RE_SUP.get_or_init(|| {
        Regex::new(r#"(?i)supported\s+efforts?\s+(?:are|include)\s+([a-zA-Z0-9_,\s-]+?)(?:\.|'|")"#)
            .unwrap()
    });
    let re_def1 = RE_DEF1.get_or_init(|| {
        Regex::new(r#"(?i)reasoning_effort\s+if\s+reasoning_effort\s+is\s+not\s+none\s+else\s+['"]([a-zA-Z0-9_-]+)['"]"#).unwrap()
    });
    let re_def2 = RE_DEF2.get_or_init(|| {
        Regex::new(r#"(?i)reasoning_effort\s*\|\s*default\(\s*['"]([a-zA-Z0-9_-]+)['"]"#).unwrap()
    });

    let mut found = Vec::new();
    for cap in re_in.captures_iter(chat_template) {
        for tok in re_tok.captures_iter(&cap[1]) {
            let low = tok[1].trim().to_lowercase();
            if !low.is_empty() && !found.contains(&low) {
                found.push(low);
            }
        }
    }
    if found.is_empty() {
        for cap in re_map.captures_iter(chat_template) {
            for tok in re_tok.captures_iter(&cap[1]) {
                let low = tok[1].trim().to_lowercase();
                if REASONING_ORDER.contains(&low.as_str()) && !found.contains(&low) {
                    found.push(low);
                }
            }
        }
    }
    if found.is_empty() {
        if let Some(cap) = re_sup.captures(chat_template) {
            for raw in cap[1].split(|c: char| c == ',' || c == '/' || c.is_whitespace()) {
                let low = raw.trim().to_lowercase();
                if REASONING_ORDER.contains(&low.as_str()) && !found.contains(&low) {
                    found.push(low);
                }
            }
        }
    }

    let mut ordered = found;
    ordered.sort_by_key(|x| {
        REASONING_ORDER
            .iter()
            .position(|&r| r == x.as_str())
            .unwrap_or(999)
    });

    let mut default_lvl = String::new();
    if let Some(cap) = re_def1
        .captures(chat_template)
        .or_else(|| re_def2.captures(chat_template))
    {
        let cand = cap[1].trim().to_lowercase();
        if ordered.is_empty() || ordered.contains(&cand) {
            default_lvl = cand;
        }
    }
    if default_lvl.is_empty() && !ordered.is_empty() {
        default_lvl = if ordered.iter().any(|x| x == "medium") {
            "medium".to_string()
        } else if ordered.iter().any(|x| x == "high") {
            "high".to_string()
        } else {
            ordered[0].clone()
        };
    }
    (ordered, default_lvl)
}

pub fn template_supports_thinking_toggle(chat_template: &str) -> bool {
    let low = chat_template.to_ascii_lowercase();
    low.contains("enable_thinking")
}

pub fn effective_api_key(key: &str) -> Option<&str> {
    let t = key.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(t)
    }
}

pub fn is_placeholder_api_key(key: &str) -> bool {
    effective_api_key(key).is_none()
}

pub fn key_is_usable(key: &str) -> bool {
    effective_api_key(key).is_some()
}

pub async fn http_json_with_headers(
    client: &reqwest::Client,
    url: &str,
    method: reqwest::Method,
    api_key: Option<&str>,
    extra_headers: &std::collections::BTreeMap<String, String>,
    payload: Option<&Value>,
    timeout_secs: f64,
) -> (u16, Option<Value>, String) {
    if let Err(e) = crate::util::validate_outbound_url_resolved(url, false, false).await {
        return (0, None, format!("Blocked outbound URL: {e}"));
    }
    let clamped = if timeout_secs.is_finite() {
        timeout_secs.clamp(0.5, 300.0)
    } else {
        5.0
    };
    let req_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs_f64(clamped))
        .build()
        .unwrap_or_else(|_| client.clone());
    let mut req = req_client
        .request(method, url)
        .timeout(Duration::from_secs_f64(clamped))
        .header("Accept", "application/json");
    if let Some(k) = api_key.and_then(effective_api_key) {
        req = req.bearer_auth(k);
    }
    for (hk, hv) in extra_headers {
        if !hk.trim().is_empty() {
            req = req.header(hk.as_str(), hv.as_str());
        }
    }
    if let Some(body) = payload {
        req = req.json(body);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let raw = crate::util::read_response_text_capped(resp, 4 * 1024 * 1024).await;
            let parsed = if raw.trim().is_empty() {
                None
            } else {
                serde_json::from_str::<Value>(&raw).ok()
            };
            (status, parsed, raw)
        }
        Err(e) => (0, None, e.to_string()),
    }
}

pub async fn http_json(
    client: &reqwest::Client,
    url: &str,
    method: reqwest::Method,
    api_key: Option<&str>,
    payload: Option<&Value>,
    timeout_secs: f64,
) -> (u16, Option<Value>, String) {
    http_json_with_headers(
        client,
        url,
        method,
        api_key,
        &std::collections::BTreeMap::new(),
        payload,
        timeout_secs,
    )
    .await
}

pub(crate) fn extract_url_host_port(url: &str) -> (String, u16) {
    let t = url.trim();
    if t.is_empty() {
        return (String::new(), 80);
    }
    let candidate = if t.contains("://") {
        t.to_string()
    } else {
        format!("http://{t}")
    };
    if let Ok(parsed) = reqwest::Url::parse(&candidate) {
        let host = parsed.host_str().unwrap_or("").to_string();
        let port = parsed.port_or_known_default().unwrap_or(80);
        return (host, port);
    }
    (String::new(), 80)
}

pub async fn tcp_reachable(url: &str, timeout_ms: u64) -> bool {
    let (host, port) = extract_url_host_port(url);
    if host.is_empty() {
        return false;
    }
    let addr = format!("{}:{}", host, port);
    matches!(
        tokio::time::timeout(
            Duration::from_millis(timeout_ms.max(50)),
            tokio::net::TcpStream::connect(&addr)
        )
        .await,
        Ok(Ok(_))
    )
}

pub fn send_wol_sync(mac: &str, broadcasts: &[String]) -> Result<Value> {
    let clean: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() != 12 {
        anyhow::bail!("Invalid MAC address: {:?}", mac);
    }
    let mac_bytes = hex::decode(&clean)?;
    let canonical_mac = format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac_bytes[0], mac_bytes[1], mac_bytes[2], mac_bytes[3], mac_bytes[4], mac_bytes[5]
    );
    let mut pkt = vec![0xffu8; 6];
    for _ in 0..16 {
        pkt.extend_from_slice(&mac_bytes);
    }
    let mut sent_to = Vec::new();
    let mut errors = Vec::new();
    match UdpSocket::bind("0.0.0.0:0") {
        Ok(sock) => {
            if let Err(e) = sock.set_broadcast(true) {
                errors.push(format!("set_broadcast: {e}"));
            }
            for target in broadcasts {
                let t = target.trim();
                if t.is_empty() {
                    continue;
                }
                let dest = if t.parse::<SocketAddr>().is_ok() {
                    t.to_string()
                } else if let Ok(ip) = t.parse::<std::net::IpAddr>() {
                    SocketAddr::new(ip, 9).to_string()
                } else {
                    format!("{t}:9")
                };
                match dest.parse::<SocketAddr>() {
                    Ok(sa) => match sock.send_to(&pkt, sa) {
                        Ok(_) => sent_to.push(dest),
                        Err(e) => errors.push(format!("{target}: {e}")),
                    },
                    Err(e) => errors.push(format!("{target}: invalid target ({e})")),
                }
            }
        }
        Err(e) => errors.push(format!("udp_bind: {e}")),
    }
    if sent_to.is_empty() {
        match Command::new("wakeonlan")
            .arg(&canonical_mac)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(st) if st.success() => sent_to.push("wakeonlan-cli".to_string()),
            Ok(st) => errors.push(format!("wakeonlan exited with {st}")),
            Err(e) => errors.push(format!("wakeonlan: {e}")),
        }
    }
    Ok(json!({
        "ok": !sent_to.is_empty(),
        "mac": canonical_mac,
        "sent_to": sent_to,
        "errors": errors,
    }))
}

pub async fn send_wol(cfg: &Value) -> Result<Value> {
    probe_clear();
    let mac = cfg["desktop"]["mac"].as_str().unwrap_or("").to_string();
    let broadcasts: Vec<String> = cfg["desktop"]["wol_broadcasts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec!["255.255.255.255".to_string()]);
    tokio::task::spawn_blocking(move || send_wol_sync(&mac, &broadcasts)).await?
}

pub(crate) fn empty_reasoning_caps() -> Value {
    json!({"reasoning_levels": [], "default_reasoning_level": "", "native_reasoning_effort": false})
}

/// Build a cache key for reasoning capabilities without embedding plaintext API keys.
pub fn reasoning_caps_cache_key(root: &str, api_key: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(api_key.unwrap_or("").as_bytes());
    let hx = hex::encode(h.finalize());
    format!("reasoning_caps|{}|{}", root, &hx[..16])
}

pub async fn probe_reasoning_capabilities(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Value {
    let trimmed = base_url.trim().trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    if root.is_empty() {
        return empty_reasoning_caps();
    }
    // Key by (root, SHA-256(api_key)) so a wrong key never serves a cached success
    // from a previous good key, without storing plaintext secrets in cache keys.
    let ckey = reasoning_caps_cache_key(root, api_key);
    if let Some(hit) = cache_get(&ckey) {
        return hit;
    }
    let (code, props_opt, _) = http_json(
        client,
        &format!("{}/props", root),
        reqwest::Method::GET,
        api_key,
        None,
        2.5,
    )
    .await;
    let res = if code == 200 {
        if let Some(props) = props_opt.as_ref() {
            crate::engines::parse_reasoning_caps_from_props(props)
        } else {
            empty_reasoning_caps()
        }
    } else {
        empty_reasoning_caps()
    };
    // Only cache successes: a 401/403 (wrong key) or a transient failure must
    // be re-probed so fixing the key is visible immediately.
    if code == 200 {
        cache_set(&ckey, res.clone(), 30.0);
    }
    res
}

pub async fn get_full_status(
    client: &reqwest::Client,
    cfg: &Value,
    skip_proxy_probes: bool,
) -> Value {
    let base = strata_base_url(cfg);
    let api_key = cfg["strata"]["api_key"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| cfg["provider"]["api_key"].as_str());
    let extra_headers = crate::util::json_string_map(&cfg["provider"]["extra_headers"]);
    let lms2_url = cfg["proxy"]["lms2_proxy_url"].as_str().unwrap_or("");
    let lms_url = cfg["proxy"]["lms_proxy_url"].as_str().unwrap_or("");

    let status_url = format!("{}/v1/status", base);
    let ((code, st_opt, raw), lms2_ok, lms_ok) = if skip_proxy_probes {
        (
            http_json_with_headers(
                client,
                &status_url,
                reqwest::Method::GET,
                api_key,
                &extra_headers,
                None,
                3.0,
            )
            .await,
            false,
            false,
        )
    } else {
        tokio::join!(
            http_json_with_headers(
                client,
                &status_url,
                reqwest::Method::GET,
                api_key,
                &extra_headers,
                None,
                3.0
            ),
            tcp_reachable(lms2_url, 1500),
            tcp_reachable(lms_url, 1500)
        )
    };

    let reachable = code == 200 && st_opt.as_ref().map(|v| v.is_object()).unwrap_or(false);
    // Strata's custom /v1/status does not exist on a plain llama-server
    // (404 "File Not Found"). Delegate to the llama.cpp adapter so
    // reachable/loaded/sleeping/context_native/chat_template_caps are accurate.
    if !reachable && code == 404 {
        let mut fb = crate::engines::probe_llama_cpp(
            client,
            "Strata Engine",
            &format!("{base}/v1"),
            cfg["strata"]["model"].as_str().unwrap_or("auto"),
            api_key.unwrap_or(""),
            &extra_headers,
            3.0,
            cfg["desktop"]["mac"].as_str().unwrap_or(""),
            true,
        )
        .await;
        if fb["desktop_reachable"].as_bool() == Some(true)
            || fb["auth_error"].as_bool() == Some(true)
        {
            fb["proxies"] = json!({
                "lms2-proxy": {"url": lms2_url, "reachable": lms2_ok},
                "lms-proxy": {"url": lms_url, "reachable": lms_ok},
            });
            fb["host"] = cfg["desktop"]["host"].clone();
            fb["port"] = cfg["desktop"]["port"].clone();
            fb["mac"] = cfg["desktop"]["mac"].clone();
            fb["supports_wol"] = json!(true);
            return fb;
        }
    }
    let caps = if reachable {
        probe_reasoning_capabilities(client, &base, api_key).await
    } else {
        empty_reasoning_caps()
    };
    let st = st_opt.unwrap_or(Value::Null);
    let gpu = st
        .get("machine")
        .and_then(|m| m.get("gpu"))
        .cloned()
        .unwrap_or(Value::Null);
    let model = if reachable {
        match st.get("model") {
            Some(Value::String(s)) if !s.trim().is_empty() => json!(s),
            Some(Value::Object(m)) => m
                .get("id")
                .or_else(|| m.get("name"))
                .cloned()
                .unwrap_or(Value::Null),
            _ => Value::Null,
        }
    } else {
        cfg["strata"]["fallback_model"].clone()
    };
    let loaded = reachable && st["loaded"].as_bool().unwrap_or(false);
    let model_name = model.as_str().unwrap_or("");
    let loaded_models = if loaded && !model_name.is_empty() {
        json!([crate::providers::clean_model_display_name(model_name)])
    } else {
        json!([])
    };
    let models = if !model_name.is_empty() {
        json!([crate::providers::clean_model_display_name(model_name)])
    } else {
        json!([])
    };

    json!({
        "desktop_reachable": reachable,
        "auth_error": code == 401 || code == 403,
        "http_status": code,
        "error": if reachable { Value::Null } else { json!(raw.chars().take(200).collect::<String>()) },
        "host": cfg["desktop"]["host"],
        "port": cfg["desktop"]["port"],
        "mac": cfg["desktop"]["mac"],
        "engine": if reachable { st["engine"].clone() } else { Value::Null },
        "engine_mode": "strata",
        "model": model,
        "models": models,
        "loaded_models": loaded_models,
        "loaded": loaded,
        "sleeping": false,
        "loading": false,
        "context_native": if reachable { st["context"]["native"].clone() } else { Value::Null },
        "concurrency_serving": if reachable { st["concurrency"]["serving"].as_u64().unwrap_or(1) } else { 1 },
        "gpu": gpu,
        "reasoning_levels": caps["reasoning_levels"],
        "default_reasoning_level": caps["default_reasoning_level"],
        "native_reasoning_effort": caps["native_reasoning_effort"],
        "reasoning_effort_rejected": caps.get("reasoning_effort_rejected").cloned().unwrap_or(json!([])),
        "supports_thinking_toggle": caps.get("supports_thinking_toggle").cloned().unwrap_or(json!(false)),
        "capabilities": caps.get("capabilities").cloned().unwrap_or(json!({})),
        "supports_wol": true,
        "supports_load": true,
        "supports_unload": true,
        "proxies": {
            "lms2-proxy": {"url": lms2_url, "reachable": lms2_ok},
            "lms-proxy": {"url": lms_url, "reachable": lms_ok},
        }
    })
}

pub async fn get_full_status_cached(client: &reqwest::Client, cfg: &Value) -> Value {
    let key = probe_key(cfg, "full");
    if let Some(hit) = cache_get(&key) {
        return hit;
    }
    let st = get_full_status(client, cfg, false).await;
    if st["desktop_reachable"].as_bool().unwrap_or(false) {
        cache_set(&key, st.clone(), PROBE_CACHE_TTL);
    }
    st
}

pub async fn get_live_context(client: &reqwest::Client, cfg: &Value) -> Value {
    crate::engines::get_engine_live_context(client, cfg).await
}

pub(crate) async fn get_strata_live_context_direct(client: &reqwest::Client, cfg: &Value) -> Value {
    let key = format!(
        "strata_live_ctx|{}:{}",
        cfg["desktop"]["host"].as_str().unwrap_or(""),
        cfg["desktop"]["port"].as_u64().unwrap_or(1234)
    );
    if let Some(hit) = cache_get(&key) {
        return hit;
    }
    let base = strata_base_url(cfg);
    let api_key = cfg["strata"]["api_key"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| cfg["provider"]["api_key"].as_str());
    let extra_headers = crate::util::json_string_map(&cfg["provider"]["extra_headers"]);
    let status_url = format!("{}/v1/status", base);
    let slots_url = format!("{}/slots", base);
    let ((c_st, st_opt, _), (c_sl, sl_opt, _)) = tokio::join!(
        http_json_with_headers(
            client,
            &status_url,
            reqwest::Method::GET,
            api_key,
            &extra_headers,
            None,
            3.0
        ),
        http_json_with_headers(
            client,
            &slots_url,
            reqwest::Method::GET,
            api_key,
            &extra_headers,
            None,
            3.0
        )
    );

    let mut ctx_native: Option<u64> = None;
    let mut ctx_used: Option<u64> = None;
    let mut cache_n: Option<u64> = None;
    let mut prompt_n: Option<u64> = None;
    let mut completion_tokens: Option<u64> = None;
    let mut is_processing = false;
    let mut slot_chat_id: Option<String> = None;

    if c_st == 200 {
        if let Some(st) = st_opt.as_ref() {
            ctx_native = st["context"]["native"]
                .as_u64()
                .or_else(|| st["cache_max_tokens"].as_u64());
            if let Some(timings) = st.get("last_timings").and_then(|v| v.as_object()) {
                cache_n = timings.get("cache_n").and_then(|v| v.as_u64());
                prompt_n = timings.get("prompt_n").and_then(|v| v.as_u64());
                completion_tokens = timings.get("predicted_n").and_then(|v| v.as_u64());
            }
        }
    }
    if c_sl == 200 {
        if let Some(slots) = sl_opt.as_ref().and_then(|v| v.as_array()) {
            let best_slot = slots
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
                        if cache_n.is_none() {
                            cache_n = slot["n_prompt_tokens_cache"].as_u64();
                        }
                        slot_chat_id = slot["chat_history"]["chat_id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(String::from);
                    }
                }
            }
            if ctx_native.is_none() {
                ctx_native = best_slot.and_then(|s| s["n_ctx"].as_u64());
            }
        }
    }
    let out = json!({
        "context_native": ctx_native,
        "context_used": ctx_used,
        "cache_n": cache_n,
        "prompt_n": prompt_n,
        "completion_tokens": completion_tokens,
        "is_processing": is_processing,
        "slot_chat_id": slot_chat_id,
    });
    if ctx_native.is_some() {
        cache_set(&key, out.clone(), 2.0);
    }
    out
}

pub async fn llama_cpp_ensure_loaded(client: &reqwest::Client, cfg: &Value) -> Value {
    crate::engines::load_engine_model(client, cfg, None, &json!({})).await
}

pub async fn llama_cpp_unload(client: &reqwest::Client, cfg: &Value) -> Value {
    crate::engines::unload_engine_model(client, cfg, None, &json!({})).await
}

pub async fn ensure_loaded(client: &reqwest::Client, cfg: &Value) -> Result<Value> {
    let base = strata_base_url(cfg);
    let api_key = cfg["strata"]["api_key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| cfg["provider"]["api_key"].as_str());
    let extra_headers = crate::util::json_string_map(&cfg["provider"]["extra_headers"]);
    let (code, st_opt, raw) = http_json_with_headers(
        client,
        &format!("{}/v1/status", base),
        reqwest::Method::GET,
        api_key,
        &extra_headers,
        None,
        4.0,
    )
    .await;
    if code == 401 || code == 403 {
        if api_key.is_some_and(|k| !k.is_empty() && !is_placeholder_api_key(k)) {
            anyhow::bail!(
                "Strata rejected API key (HTTP {code}); check the saved connection key against the engine's --api-key"
            );
        }
        anyhow::bail!(
            "Strata at {base} requires an API key (HTTP {code}) but the saved key is empty or a placeholder; set a real key in Settings"
        );
    }
    let st = st_opt.filter(|_| code == 200).ok_or_else(|| {
        anyhow::anyhow!("Strata at {} is unreachable (HTTP {}: {})", base, code, raw)
    })?;
    if st["loaded"].as_bool().unwrap_or(false) {
        return Ok(st);
    }

    let t0 = std::time::Instant::now();
    let timeout_raw = cfg["strata"]["load_timeout_seconds"]
        .as_f64()
        .unwrap_or(300.0);
    let timeout_secs = if timeout_raw.is_finite() {
        timeout_raw.clamp(1.0, 600.0)
    } else {
        300.0
    };
    let (lcode, lobj, lraw) = http_json_with_headers(
        client,
        &format!("{}/v1/load", base),
        reqwest::Method::POST,
        api_key,
        &extra_headers,
        Some(&json!({})),
        timeout_secs.min(300.0),
    )
    .await;
    if lcode == 401 || lcode == 403 {
        anyhow::bail!("Strata rejected API key on load (HTTP {}: {})", lcode, lraw);
    }
    // llama.cpp single-model servers have no /v1/load or /v1/unload: a 404 here
    // means the endpoint is the wrong kind of server, not a transient failure.
    // The model is already resident in the process (or sleeping, in which case
    // the next request wakes it), so treat 404 as already-loaded rather than
    // erroring every turn. Strata's custom API never returns 404 for /v1/load.
    if lcode == 404 {
        return Ok(
            json!({"loaded": true, "note": "llama.cpp single-model server: no /v1/load endpoint; model is resident (or wakes on next request)"}),
        );
    }
    if lcode != 0 && !(200..300).contains(&lcode) {
        anyhow::bail!("Strata load failed (HTTP {}: {})", lcode, lraw);
    }
    if lcode == 200 {
        if let Some(obj) = lobj {
            if obj["loaded"].as_bool().unwrap_or(false) {
                return Ok(obj);
            }
        }
    }
    while t0.elapsed().as_secs_f64() < timeout_secs {
        let (c2, st2_opt, _) = http_json(
            client,
            &format!("{}/v1/status", base),
            reqwest::Method::GET,
            api_key,
            None,
            5.0,
        )
        .await;
        if c2 == 200 {
            if let Some(st2) = st2_opt {
                if st2["loaded"].as_bool().unwrap_or(false) {
                    return Ok(st2);
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    anyhow::bail!(
        "Strata model did not finish loading within {}s",
        timeout_secs as u64
    )
}

pub async fn unload_model(client: &reqwest::Client, cfg: &Value) -> Value {
    let base = strata_base_url(cfg);
    let api_key = cfg["strata"]["api_key"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| cfg["provider"]["api_key"].as_str());
    let extra_headers = crate::util::json_string_map(&cfg["provider"]["extra_headers"]);
    let (code, obj, raw) = http_json_with_headers(
        client,
        &format!("{}/v1/unload", base),
        reqwest::Method::POST,
        api_key,
        &extra_headers,
        Some(&json!({})),
        30.0,
    )
    .await;
    if code == 409 {
        return json!({
            "ok": false,
            "busy": true,
            "http_status": 409,
            "error": "Engine is currently busy processing a request (HTTP 409)",
            "response": obj.unwrap_or_else(|| json!(raw.chars().take(200).collect::<String>())),
        });
    }
    json!({
        "ok": code == 200 || code == 404,
        "http_status": code,
        "response": obj.unwrap_or_else(|| json!(raw.chars().take(200).collect::<String>())),
        // 404 = single-model llama.cpp server with no /v1/unload; the model
        // stays resident in the process (use --sleep-idle-seconds on the
        // engine to free RAM on idle). Reported as ok so idle-unload and
        // /unload do not error-loop against a server that cannot unload.
        "unsupported": code == 404,
    })
}

pub async fn resolve_proxy_url(
    cfg: &Value,
    preferred_mode: Option<&str>,
) -> Result<(String, String)> {
    let mode = preferred_mode
        .filter(|s| !s.trim().is_empty())
        .or_else(|| cfg["proxy"]["mode"].as_str())
        .unwrap_or("lms2-proxy");
    let lms2_url = cfg["proxy"]["lms2_proxy_url"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let lms_url = cfg["proxy"]["lms_proxy_url"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let direct_url = cfg["proxy"]["direct_url"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("{}/v1", strata_base_url(cfg)));

    if mode == "direct" {
        return Ok((direct_url, "direct".to_string()));
    }
    if mode == "lms-proxy" {
        if tcp_reachable(&lms_url, 1500).await {
            return Ok((lms_url, "lms-proxy".to_string()));
        }
        if tcp_reachable(&lms2_url, 1500).await {
            return Ok((lms2_url, "lms2-proxy".to_string()));
        }
        anyhow::bail!("Proxies unreachable ({}, {})", lms_url, lms2_url);
    }
    if tcp_reachable(&lms2_url, 1500).await {
        return Ok((lms2_url, "lms2-proxy".to_string()));
    }
    if tcp_reachable(&lms_url, 1500).await {
        return Ok((lms_url, "lms-proxy".to_string()));
    }
    if mode == "auto" && tcp_reachable(&direct_url, 1500).await {
        return Ok((direct_url, "direct".to_string()));
    }
    anyhow::bail!("Proxies unreachable ({}, {})", lms2_url, lms_url);
}
