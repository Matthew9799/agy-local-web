use super::reasoning::effective_api_key;
use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};

use crate::cache::{cache_delete, cache_get, cache_set};

pub(crate) const REASONING_ORDER: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];
pub(crate) const PROBE_CACHE_TTL: f64 = 3.0;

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

pub(crate) fn root_url_preserving_scheme(raw: &str) -> String {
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

pub(crate) fn probe_key(cfg: &Value, kind: &str) -> String {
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

