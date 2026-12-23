//! URL helpers for engine endpoints. Split 1:1 from `engines.rs` (v5.23.0).

use std::net::IpAddr;

use crate::providers::normalize_v1_base_url;

pub fn root_url_from_base(base_url: &str) -> String {
    let u = base_url.trim().trim_end_matches('/');
    u.strip_suffix("/v1").unwrap_or(u).to_string()
}

pub fn v1_url_from_base(base_url: &str) -> String {
    let norm = normalize_v1_base_url(base_url);
    if norm.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = reqwest::Url::parse(&norm) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let p = parsed.path().trim_end_matches('/');
        if p == "/v1" || p.ends_with("/v1") {
            return parsed.as_str().trim_end_matches('/').to_string();
        }
        let next_path = if p.is_empty() {
            "/v1".to_string()
        } else {
            format!("{p}/v1")
        };
        parsed.set_path(&next_path);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    if norm.ends_with("/v1") {
        norm
    } else {
        format!("{norm}/v1")
    }
}

pub fn is_local_host(url: &str) -> bool {
    let t = url.trim();
    if t.is_empty() {
        return false;
    }
    let cand = if t.contains("://") {
        t.to_string()
    } else {
        format!("http://{t}")
    };
    let Ok(parsed) = reqwest::Url::parse(&cand) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip.to_canonical() {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
            IpAddr::V6(v6) => {
                let segs = v6.segments();
                v6.is_loopback() || (segs[0] & 0xfe00) == 0xfc00
            }
        };
    }
    h == "localhost"
        || h == "host.docker.internal"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".lan")
        || !h.contains('.')
}
