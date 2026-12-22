use super::urls::{REASONING_ORDER, PROBE_CACHE_TTL, no_redirect_client, strata_upstream_resolved, auth_fingerprint, apply_validated_extra_headers};
use super::reasoning::effective_api_key;
use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use crate::cache::{cache_delete, cache_get, cache_set};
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

