//! Shared pure utility helpers across backend modules (time, base64, slugs, env, mutexes, JSON maps).

pub mod git;
pub mod host;
pub mod io;

use std::collections::BTreeMap;
use std::fs::Metadata;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use futures_util::StreamExt;
use serde_json::Value;

/// Current UNIX timestamp in fractional seconds.
pub fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Extract file modification time as fractional UNIX epoch seconds.
pub fn mtime_secs(md: &Metadata) -> f64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Decode base64/base64url strings flexibly across padded and unpadded variants.
pub fn decode_b64u_flex(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let t = s.trim();
    URL_SAFE_NO_PAD
        .decode(t)
        .or_else(|_| URL_SAFE.decode(t))
        .or_else(|_| STANDARD_NO_PAD.decode(t))
        .or_else(|_| STANDARD.decode(t))
}

/// Zero-regex lowercase ASCII slugifier, collapsing non-allowed runs to `-`.
pub fn slugify_chars(raw: &str, allow_dot: bool, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut prev_dash = true; // suppresses leading '-'
    for ch in raw.trim().chars() {
        let low = ch.to_ascii_lowercase();
        let allowed =
            low.is_ascii_alphanumeric() || low == '_' || low == '-' || (allow_dot && low == '.');
        if allowed {
            if low == '-' {
                if !prev_dash && !out.is_empty() {
                    out.push('-');
                    prev_dash = true;
                }
            } else {
                out.push(low);
                prev_dash = false;
            }
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let capped: String = out.chars().take(max_len).collect();
    capped
        .trim_matches(|c| c == '-' || c == '_' || (allow_dot && c == '.'))
        .to_string()
}

/// Lowercase ASCII slugifier allowing `[a-z0-9_-]`.
pub fn slugify(raw: &str, max_len: usize) -> String {
    slugify_chars(raw, false, max_len)
}

/// Parse a comma-separated environment variable into trimmed non-empty strings.
pub fn env_csv(var: &str) -> Vec<String> {
    let Ok(raw) = std::env::var(var) else {
        return Vec::new();
    };
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Return true if an environment variable holds a common truthy literal.
pub fn env_truthy(var: &str) -> bool {
    matches!(
        std::env::var(var)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Lock a `Mutex`, recovering gracefully if a prior thread panicked (`panic = "unwind"`).
pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Coerce a JSON object's entries into a sorted `BTreeMap<String, String>`.
pub fn json_string_map(v: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            let clean_k = k.trim();
            if !clean_k.is_empty() {
                let s = val
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| val.to_string());
                out.insert(clean_k.to_string(), s);
            }
        }
    }
    out
}

/// True if `ip` is link-local (including cloud metadata 169.254.169.254 / fe80::),
/// unspecified / `0.0.0.0/8` / `::`, broadcast (`255.255.255.255`), or — when
/// `block_private` is true — loopback, RFC1918/ULA private, CGNAT (`100.64.0.0/10`),
/// reserved (`240.0.0.0/4`), or multicast.
pub fn is_disallowed_ip(ip: IpAddr, block_private: bool) -> bool {
    let c = ip.to_canonical();
    match c {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let is_zero_net = o[0] == 0;
            let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
            let is_reserved = o[0] >= 240;
            if v4.is_link_local() || v4.is_unspecified() || is_zero_net || v4.is_broadcast() {
                return true;
            }
            if block_private
                && (v4.is_loopback()
                    || v4.is_private()
                    || v4.is_multicast()
                    || is_cgnat
                    || is_reserved)
            {
                return true;
            }
            false
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_ula = (segs[0] & 0xfe00) == 0xfc00;
            let is_nat64 = segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0];
            if is_link_local || v6.is_unspecified() {
                return true;
            }
            if is_nat64 {
                let embedded_v4 = IpAddr::V4(std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                ));
                if is_disallowed_ip(embedded_v4, block_private) {
                    return true;
                }
            }
            block_private && (v6.is_loopback() || is_ula || v6.is_multicast())
        }
    }
}

/// Validate scheme, host, and literal IP of an outbound HTTP(S) URL synchronously.
pub fn validate_outbound_url(
    raw: &str,
    require_https: bool,
    block_private: bool,
) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(raw.trim()).map_err(|_| "Invalid URL".to_string())?;
    let scheme = parsed.scheme();
    if require_https {
        if scheme != "https" {
            return Err("HTTPS URL is required".to_string());
        }
    } else if scheme != "http" && scheme != "https" {
        return Err("URL must use http or https scheme".to_string());
    }
    let Some(host) = parsed.host_str() else {
        return Err("URL missing host".to_string());
    };
    let host_low = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host_low.is_empty() {
        return Err("URL missing host".to_string());
    }
    if block_private
        && (host_low == "localhost"
            || host_low.ends_with(".localhost")
            || host_low.ends_with(".local"))
    {
        return Err("Refusing local/private endpoint URL".to_string());
    }
    if let Ok(ip) = host_low.parse::<IpAddr>() {
        if is_disallowed_ip(ip, block_private) {
            return Err("Endpoint IP address is not allowed".to_string());
        }
    }
    Ok(parsed)
}

/// Validate an outbound URL including DNS resolution (blocks hostnames resolving
/// to link-local / cloud metadata / unspecified / broadcast / 0.0.0.0/8 IPs, and
/// private/loopback/CGNAT/reserved/multicast when `block_private` is true),
/// returning the resolved `SocketAddr`s so callers can pin them against DNS rebinding.
/// When `block_private` is true, DNS errors, timeouts, or empty results fail closed.
pub async fn validate_outbound_url_resolved_addrs(
    raw: &str,
    require_https: bool,
    block_private: bool,
) -> Result<(reqwest::Url, Vec<std::net::SocketAddr>), String> {
    let parsed = validate_outbound_url(raw, require_https, block_private)?;
    let Some(host) = parsed.host_str() else {
        return Err("URL missing host".to_string());
    };
    let host_low = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let port = parsed.port_or_known_default().unwrap_or(80);
    if let Ok(ip) = host_low.parse::<IpAddr>() {
        return Ok((parsed, vec![std::net::SocketAddr::new(ip, port)]));
    }
    let lookup = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::lookup_host((host_low.as_str(), port)),
    )
    .await;
    match lookup {
        Ok(Ok(iter)) => {
            let addrs: Vec<std::net::SocketAddr> = iter.collect();
            if addrs.is_empty() {
                if block_private {
                    return Err("Endpoint host resolved to no addresses".to_string());
                }
                return Ok((parsed, Vec::new()));
            }
            for sa in &addrs {
                if is_disallowed_ip(sa.ip(), block_private) {
                    return Err(format!(
                        "Endpoint host resolves to disallowed IP address ({})",
                        sa.ip()
                    ));
                }
            }
            Ok((parsed, addrs))
        }
        Ok(Err(e)) => {
            if block_private {
                Err(format!("Failed to resolve endpoint host: {e}"))
            } else {
                Ok((parsed, Vec::new()))
            }
        }
        Err(_) => {
            if block_private {
                Err("Timed out resolving endpoint host".to_string())
            } else {
                Ok((parsed, Vec::new()))
            }
        }
    }
}

/// Validate an outbound URL including DNS resolution (blocks hostnames resolving
/// to link-local / cloud metadata / unspecified IPs, and private/loopback when
/// `block_private` is true). Fails closed on DNS error/timeout when `block_private` is true.
pub async fn validate_outbound_url_resolved(
    raw: &str,
    require_https: bool,
    block_private: bool,
) -> Result<reqwest::Url, String> {
    validate_outbound_url_resolved_addrs(raw, require_https, block_private)
        .await
        .map(|(url, _)| url)
}

/// Build a no-redirect `reqwest::Client` pinned to the pre-validated `addrs`
/// (mitigating DNS rebinding TOCTOU) when `host` is a domain name.
pub fn build_pinned_client(
    url: &reqwest::Url,
    addrs: &[std::net::SocketAddr],
    connect_timeout: std::time::Duration,
    total_timeout: Option<std::time::Duration>,
) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout);
    if let Some(t) = total_timeout {
        b = b.timeout(t);
    }
    if let Some(host) = url.host_str() {
        let pin_host = host.trim_matches(['[', ']']);
        if !addrs.is_empty() && pin_host.parse::<IpAddr>().is_err() {
            b = b.resolve_to_addrs(pin_host, addrs);
        }
    }
    b.build().map_err(|e| format!("HTTP client error: {e}"))
}

/// Read an HTTP response body into UTF-8 text with a hard byte cap to prevent OOM.
pub async fn read_response_text_capped(resp: reqwest::Response, max_bytes: usize) -> String {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(max_bytes.min(64 * 1024));
    while let Some(Ok(chunk)) = stream.next().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}
