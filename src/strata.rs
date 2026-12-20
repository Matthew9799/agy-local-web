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

fn sanitize_desktop_host_port(cfg: &Value) -> Option<(String, u16)> {
    let raw_host = cfg["desktop"]["host"]
        .as_str()
        .unwrap_or("host.docker.internal")
        .trim();
    let unbracketed = raw_host.trim_matches(['[', ']']);
    if unbracketed.is_empty()
        || unbracketed
            .chars()
            .any(|c| matches!(c, '@' | '/' | '?' | '#') || c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let port = cfg["desktop"]["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
        .unwrap_or(1234);
    let host = if unbracketed.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{unbracketed}]")
    } else {
        raw_host.to_string()
    };
    Some((host, port))
}

fn root_url_preserving_scheme(raw: &str) -> String {
    let t = raw.trim().trim_end_matches('/');
    if t.is_empty() {
        return String::new();
    }
    let cand = if t.contains("://") {
        t.to_string()
    } else {
        format!("http://{t}")
    };
    if let Ok(mut parsed) = reqwest::Url::parse(&cand) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let p = parsed.path().trim_end_matches('/');
        let root_path = p.strip_suffix("/v1").unwrap_or(p).to_string();
        parsed.set_path(&root_path);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    t.strip_suffix("/v1").unwrap_or(t).to_string()
}

pub(crate) fn strata_upstream_resolved(
    cfg: &Value,
) -> (
    String,
    Option<String>,
    String,
    std::collections::BTreeMap<String, String>,
) {
    let ptype = cfg["provider"]["type"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let extra_headers = crate::util::json_string_map(&cfg["provider"]["extra_headers"]);
    if ptype == "strata" {
        let up = crate::providers::get_provider_upstream(cfg);
        let base = root_url_preserving_scheme(up["base_url"].as_str().unwrap_or(""));
        let api_key = up["api_key"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(String::from);
        let model = up["model"].as_str().unwrap_or("auto").to_string();
        let hdrs = crate::util::json_string_map(&up["extra_headers"]);
        return (base, api_key, model, hdrs);
    }
    let base = sanitize_desktop_host_port(cfg)
        .map(|(h, p)| format!("http://{h}:{p}"))
        .unwrap_or_default();
    let api_key = cfg["strata"]["api_key"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(String::from);
    let model = cfg["strata"]["model"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            cfg["provider"]["model"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("auto")
        .to_string();
    (base, api_key, model, extra_headers)
}

pub fn strata_base_url(cfg: &Value) -> String {
    let ptype = cfg["provider"]["type"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ptype == "strata" {
        let up = crate::providers::get_provider_upstream(cfg);
        return root_url_preserving_scheme(up["base_url"].as_str().unwrap_or(""));
    }
    sanitize_desktop_host_port(cfg)
        .map(|(h, p)| format!("http://{h}:{p}"))
        .unwrap_or_default()
}

/// Shared no-redirect HTTP client with a short connect timeout so callers
/// never rebuild TLS pools per request and never follow redirects across hosts.
pub(crate) fn no_redirect_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("failed to build shared no-redirect HTTP client")
    })
}

/// Short SHA-256 fingerprint of `(api_key, extra_headers)` for cache isolation
/// without embedding plaintext secrets in cache keys.
pub(crate) fn auth_fingerprint(
    api_key: Option<&str>,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(api_key.unwrap_or("").as_bytes());
    h.update(b"\0");
    for (k, v) in extra_headers {
        h.update(k.trim().to_ascii_lowercase().as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update(b"\n");
    }
    let hx = hex::encode(h.finalize());
    hx[..16].to_string()
}

/// Validate and append user-configured `extra_headers`, rejecting CR/LF/control
/// characters and skipping hop-by-hop headers (plus `authorization` when an
/// API key is already set).
pub(crate) fn apply_validated_extra_headers(
    mut req: reqwest::RequestBuilder,
    extra_headers: &std::collections::BTreeMap<String, String>,
    has_api_key: bool,
) -> reqwest::RequestBuilder {
    use reqwest::header::{HeaderName, HeaderValue};
    for (hk, hv) in extra_headers {
        let k = hk.trim();
        if k.is_empty() {
            continue;
        }
        if k.bytes().any(|b| b < 0x20 || b == 0x7f) || hv.bytes().any(|b| b < 0x20 || b == 0x7f) {
            continue;
        }
        let Ok(name) = HeaderName::from_bytes(k.as_bytes()) else {
            continue;
        };
        let low = name.as_str();
        if matches!(
            low,
            "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "te"
                | "trailers"
                | "upgrade"
                | "proxy-authenticate"
        ) || (has_api_key
            && matches!(
                low,
                "authorization" | "x-api-key" | "x-goog-api-key" | "proxy-authorization"
            ))
        {
            continue;
        }
        let Ok(mut val) = HeaderValue::from_str(hv) else {
            continue;
        };
        if matches!(
            low,
            "authorization"
                | "proxy-authorization"
                | "x-api-key"
                | "x-goog-api-key"
                | "api-key"
                | "x-auth-token"
                | "cookie"
        ) {
            val.set_sensitive(true);
        }
        req = req.header(name, val);
    }
    req
}

fn probe_key(cfg: &Value, kind: &str) -> String {
    let (base, api_key, _, extra_headers) = strata_upstream_resolved(cfg);
    let fp = auth_fingerprint(
        api_key.as_deref().and_then(effective_api_key),
        &extra_headers,
    );
    format!(
        "strata_probe:{}|{}|{}|{}",
        kind,
        base,
        cfg["proxy"]["mode"].as_str().unwrap_or("auto"),
        fp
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
    _client: &reqwest::Client,
    url: &str,
    method: reqwest::Method,
    api_key: Option<&str>,
    extra_headers: &std::collections::BTreeMap<String, String>,
    payload: Option<&Value>,
    timeout_secs: f64,
) -> (u16, Option<Value>, String) {
    let (validated_url, addrs) =
        match crate::util::validate_outbound_url_resolved_addrs(url, false, false).await {
            Ok(v) => v,
            Err(e) => return (0, None, format!("Blocked outbound URL: {e}")),
        };
    let clamped = if timeout_secs.is_finite() {
        timeout_secs.clamp(0.5, 300.0)
    } else {
        5.0
    };
    let host_non_ip = validated_url.host_str().is_some_and(|h| {
        h.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
    });
    if host_non_ip && addrs.is_empty() {
        return (
            0,
            None,
            "Failed to resolve endpoint host (refusing unpinned fallback)".to_string(),
        );
    }
    let pinned_holder;
    let req_client: &reqwest::Client = if !addrs.is_empty() && host_non_ip {
        pinned_holder = match crate::util::build_pinned_client(
            &validated_url,
            &addrs,
            Duration::from_secs(5),
            Some(Duration::from_secs_f64(clamped)),
        ) {
            Ok(c) => c,
            Err(e) => return (0, None, e),
        };
        &pinned_holder
    } else {
        no_redirect_client()
    };
    let mut req = req_client
        .request(method, validated_url.as_str())
        .timeout(Duration::from_secs_f64(clamped))
        .header("Accept", "application/json");
    let eff_key = api_key.and_then(effective_api_key);
    if let Some(k) = eff_key {
        req = req.bearer_auth(k);
    }
    req = apply_validated_extra_headers(req, extra_headers, eff_key.is_some());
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
        Err(e) => (0, None, e.without_url().to_string()),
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
    if url.trim().is_empty() {
        return false;
    }
    let Ok((_parsed, addrs)) =
        crate::util::validate_outbound_url_resolved_addrs(url, false, false).await
    else {
        return false;
    };
    if !addrs.is_empty() {
        let dur = Duration::from_millis(timeout_ms.max(50));
        for sa in addrs {
            if matches!(
                tokio::time::timeout(dur, tokio::net::TcpStream::connect(sa)).await,
                Ok(Ok(_))
            ) {
                return true;
            }
        }
        return false;
    }
    false
}

const MAX_WOL_BROADCASTS: usize = 16;

fn validate_wol_mac(mac: &str) -> Result<([u8; 6], String)> {
    if !mac.bytes().all(|b| {
        b.is_ascii_hexdigit() || matches!(b, b':' | b'.' | b'-') || b.is_ascii_whitespace()
    }) {
        anyhow::bail!("Invalid characters in MAC address: {:?}", mac);
    }
    let clean: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() != 12 {
        anyhow::bail!("Invalid MAC address: {:?}", mac);
    }
    let bytes_vec = hex::decode(&clean)?;
    let mut mac_bytes = [0u8; 6];
    mac_bytes.copy_from_slice(&bytes_vec);
    let canonical_mac = format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac_bytes[0], mac_bytes[1], mac_bytes[2], mac_bytes[3], mac_bytes[4], mac_bytes[5]
    );
    Ok((mac_bytes, canonical_mac))
}

fn send_wol_udp_only(mac_bytes: &[u8; 6], broadcasts: &[String]) -> (Vec<String>, Vec<String>) {
    let mut pkt = vec![0xffu8; 6];
    for _ in 0..16 {
        pkt.extend_from_slice(mac_bytes);
    }
    let mut sent_to = Vec::new();
    let mut errors = Vec::new();
    match UdpSocket::bind("0.0.0.0:0") {
        Ok(sock) => {
            if let Err(e) = sock.set_broadcast(true) {
                errors.push(format!("set_broadcast: {e}"));
            }
            if broadcasts.len() > MAX_WOL_BROADCASTS {
                errors.push(format!(
                    "broadcast list capped at {MAX_WOL_BROADCASTS} entries"
                ));
            }
            for target in broadcasts.iter().take(MAX_WOL_BROADCASTS) {
                let t = target.trim();
                if t.is_empty() {
                    continue;
                }
                let sa: SocketAddr = match t.parse::<SocketAddr>() {
                    Ok(s) => s,
                    Err(_) => match t.parse::<std::net::IpAddr>() {
                        Ok(ip) => SocketAddr::new(ip, 9),
                        Err(e) => {
                            errors.push(format!("{target}: invalid target ({e})"));
                            continue;
                        }
                    },
                };
                let allowed_ip = match sa.ip() {
                    std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_broadcast(),
                    std::net::IpAddr::V6(_) => false,
                };
                if !allowed_ip || (sa.port() != 7 && sa.port() != 9) {
                    errors.push(format!(
                        "{target}: target must be IPv4 private or broadcast on port 7 or 9"
                    ));
                    continue;
                }
                match sock.send_to(&pkt, sa) {
                    Ok(_) => sent_to.push(sa.to_string()),
                    Err(e) => errors.push(format!("{target}: {e}")),
                }
            }
        }
        Err(e) => errors.push(format!("udp_bind: {e}")),
    }
    (sent_to, errors)
}

pub fn send_wol_sync(mac: &str, broadcasts: &[String]) -> Result<Value> {
    let (mac_bytes, canonical_mac) = validate_wol_mac(mac)?;
    let (mut sent_to, mut errors) = send_wol_udp_only(&mac_bytes, broadcasts);
    if sent_to.is_empty() {
        match Command::new("wakeonlan")
            .arg(&canonical_mac)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) if st.success() => {
                            sent_to.push("wakeonlan-cli".to_string());
                            break;
                        }
                        Ok(Some(st)) => {
                            errors.push(format!("wakeonlan exited with {st}"));
                            break;
                        }
                        Ok(None) => {
                            if std::time::Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                errors.push("wakeonlan timed out after 10s".to_string());
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(e) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            errors.push(format!("wakeonlan: {e}"));
                            break;
                        }
                    }
                }
            }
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
                .take(MAX_WOL_BROADCASTS)
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec!["255.255.255.255".to_string()]);
    let (mac_bytes, canonical_mac) = validate_wol_mac(&mac)?;
    let (mut sent_to, mut errors) =
        tokio::task::spawn_blocking(move || send_wol_udp_only(&mac_bytes, &broadcasts)).await?;
    if sent_to.is_empty() {
        let mut cmd = tokio::process::Command::new("wakeonlan");
        cmd.arg(&canonical_mac)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(10), cmd.status()).await {
            Ok(Ok(st)) if st.success() => sent_to.push("wakeonlan-cli".to_string()),
            Ok(Ok(st)) => errors.push(format!("wakeonlan exited with {st}")),
            Ok(Err(e)) => errors.push(format!("wakeonlan: {e}")),
            Err(_) => errors.push("wakeonlan timed out after 10s".to_string()),
        }
    }
    Ok(json!({
        "ok": !sent_to.is_empty(),
        "mac": canonical_mac,
        "sent_to": sent_to,
        "errors": errors,
    }))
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

/// Build a cache key for reasoning capabilities incorporating both `api_key`
/// and `extra_headers` (delegates to [`reasoning_caps_cache_key`] when no
/// extra headers are present so existing readers remain compatible).
pub fn reasoning_caps_cache_key_with_headers(
    root: &str,
    api_key: Option<&str>,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> String {
    if extra_headers.is_empty() {
        return reasoning_caps_cache_key(root, api_key);
    }
    let fp = auth_fingerprint(api_key, extra_headers);
    format!("reasoning_caps|{}|{}", root, fp)
}

pub async fn probe_reasoning_capabilities(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Value {
    probe_reasoning_capabilities_with_headers(
        client,
        base_url,
        api_key,
        &std::collections::BTreeMap::new(),
    )
    .await
}

pub async fn probe_reasoning_capabilities_with_headers(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Value {
    let root = root_url_preserving_scheme(base_url);
    if root.is_empty() {
        return empty_reasoning_caps();
    }
    // Key by (root, SHA-256(api_key, extra_headers)) so a wrong key/header never
    // serves a cached success from a previous good key.
    let ckey = reasoning_caps_cache_key_with_headers(&root, api_key, extra_headers);
    if let Some(hit) = cache_get(&ckey) {
        return hit;
    }
    let (code, props_opt, _) = http_json_with_headers(
        client,
        &format!("{}/props", root),
        reqwest::Method::GET,
        api_key,
        extra_headers,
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
    let (base, api_key_owned, strata_model, extra_headers) = strata_upstream_resolved(cfg);
    let api_key = api_key_owned.as_deref();
    let lms2_url = cfg["proxy"]["lms2_proxy_url"].as_str().unwrap_or("");
    let lms_url = cfg["proxy"]["lms_proxy_url"].as_str().unwrap_or("");
    if base.is_empty() {
        return json!({
            "desktop_reachable": false,
            "auth_error": false,
            "http_status": 0,
            "error": "Invalid Strata host or URL",
            "host": cfg["desktop"]["host"],
            "port": cfg["desktop"]["port"],
            "mac": cfg["desktop"]["mac"],
            "engine": Value::Null,
            "engine_mode": "strata",
            "model": cfg["strata"]["fallback_model"].clone(),
            "models": [],
            "loaded_models": [],
            "loaded": false,
            "sleeping": false,
            "loading": false,
            "supports_wol": true,
            "supports_load": true,
            "supports_unload": true,
            "proxies": {
                "lms2-proxy": {"url": lms2_url, "reachable": false},
                "lms-proxy": {"url": lms_url, "reachable": false},
            }
        });
    }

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
            &strata_model,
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
        probe_reasoning_capabilities_with_headers(client, &base, api_key, &extra_headers).await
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
    let (base, api_key_owned, _, extra_headers) = strata_upstream_resolved(cfg);
    let api_key = api_key_owned.as_deref();
    if base.is_empty() {
        return json!({
            "context_native": Value::Null,
            "context_used": Value::Null,
            "cache_n": Value::Null,
            "prompt_n": Value::Null,
            "completion_tokens": Value::Null,
            "is_processing": false,
            "slot_chat_id": Value::Null,
        });
    }
    let fp = auth_fingerprint(api_key.and_then(effective_api_key), &extra_headers);
    let key = format!("strata_live_ctx|{base}|{fp}");
    if let Some(hit) = cache_get(&key) {
        return hit;
    }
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
    let (base, api_key_owned, _, extra_headers) = strata_upstream_resolved(cfg);
    if base.is_empty() {
        anyhow::bail!("Invalid Strata host or URL");
    }
    let api_key = api_key_owned.as_deref();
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
        anyhow::anyhow!(
            "Strata at {} is unreachable (HTTP {}: {})",
            base,
            code,
            raw.chars().take(200).collect::<String>()
        )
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
        anyhow::bail!(
            "Strata rejected API key on load (HTTP {}: {})",
            lcode,
            lraw.chars().take(200).collect::<String>()
        );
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
        anyhow::bail!(
            "Strata load failed (HTTP {}: {})",
            lcode,
            lraw.chars().take(200).collect::<String>()
        );
    }
    if lcode == 200 {
        if let Some(obj) = lobj {
            if obj["loaded"].as_bool().unwrap_or(false) {
                return Ok(obj);
            }
        }
    }
    while t0.elapsed().as_secs_f64() < timeout_secs {
        let (c2, st2_opt, _) = http_json_with_headers(
            client,
            &format!("{}/v1/status", base),
            reqwest::Method::GET,
            api_key,
            &extra_headers,
            None,
            5.0,
        )
        .await;
        if c2 == 401 || c2 == 403 {
            anyhow::bail!("Strata rejected API key while polling load status (HTTP {c2})");
        }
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
    let (base, api_key_owned, _, extra_headers) = strata_upstream_resolved(cfg);
    if base.is_empty() {
        return json!({
            "ok": false,
            "http_status": 0,
            "error": "Invalid Strata host or URL",
        });
    }
    let api_key = api_key_owned.as_deref();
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
        .unwrap_or_else(|| {
            let b = strata_base_url(cfg);
            if b.is_empty() {
                String::new()
            } else {
                format!("{b}/v1")
            }
        });

    if mode == "direct" {
        if direct_url.is_empty() {
            anyhow::bail!("Invalid direct URL or Strata host");
        }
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
