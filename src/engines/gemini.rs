//! Gemini live model discovery. Split 1:1 from `engines.rs` (v5.23.0).

use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cache::{cache_get, cache_set};

pub fn gemini_api_base_url() -> String {
    std::env::var("GEMINI_API_BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string())
}

pub(crate) async fn fetch_gemini_models_live(
    _client: &reqwest::Client,
    api_key: &str,
    timeout_secs: f64,
    use_cache: bool,
) -> (u16, Vec<Value>, Option<String>) {
    let mut h = Sha256::new();
    h.update(api_key.as_bytes());
    let fp = hex::encode(h.finalize());
    let ckey = format!("gemini_models|{}|{}", gemini_api_base_url(), &fp[..16]);
    if use_cache {
        if let Some(hit) = cache_get(&ckey) {
            if let Some(arr) = hit["models"].as_array() {
                return (200, arr.clone(), None);
            }
        }
    }
    let url = format!("{}/v1beta/models?pageSize=100", gemini_api_base_url());
    let (validated_url, addrs) =
        match crate::util::validate_outbound_url_resolved_addrs(&url, false, false).await {
            Ok(v) => v,
            Err(e) => return (0, Vec::new(), Some(format!("Blocked outbound URL: {e}"))),
        };
    let host_non_ip = validated_url.host_str().is_some_and(|h| {
        h.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
    });
    if host_non_ip && addrs.is_empty() {
        return (
            0,
            Vec::new(),
            Some("Failed to resolve Gemini API host".to_string()),
        );
    }
    let mut key_hdr = match reqwest::header::HeaderValue::from_str(api_key.trim()) {
        Ok(v) => v,
        Err(_) => {
            return (
                0,
                Vec::new(),
                Some("Invalid Gemini API key header value".to_string()),
            )
        }
    };
    key_hdr.set_sensitive(true);
    let clamped = if timeout_secs.is_finite() {
        timeout_secs.clamp(0.5, 30.0)
    } else {
        5.0
    };
    let pinned = match crate::util::build_pinned_client(
        &validated_url,
        &addrs,
        Duration::from_secs(5),
        Some(Duration::from_secs_f64(clamped)),
    ) {
        Ok(c) => c,
        Err(e) => return (0, Vec::new(), Some(e)),
    };
    let resp = match pinned
        .get(validated_url.as_str())
        .header("x-goog-api-key", key_hdr)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs_f64(clamped))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return (0, Vec::new(), Some(e.without_url().to_string())),
    };
    let code = resp.status().as_u16();
    let raw = crate::util::read_response_text_capped(resp, 4 * 1024 * 1024).await;
    if code != 200 {
        return (
            code,
            Vec::new(),
            Some(format!(
                "Gemini API error (HTTP {code}): {}",
                raw.chars().take(160).collect::<String>()
            )),
        );
    }
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let mut details = Vec::new();
    if let Some(arr) = parsed["models"].as_array() {
        for item in arr {
            let supports_gen = item["supportedGenerationMethods"]
                .as_array()
                .map(|m| m.iter().any(|x| x.as_str() == Some("generateContent")))
                .unwrap_or(false);
            if !supports_gen {
                continue;
            }
            if let Some(name) = item["name"].as_str() {
                let id = name.strip_prefix("models/").unwrap_or(name).to_string();
                details.push(json!({
                    "id": id,
                    "display_name": item["displayName"].as_str(),
                    "input_token_limit": item["inputTokenLimit"].as_u64(),
                    "output_token_limit": item["outputTokenLimit"].as_u64(),
                    "thinking": item["thinking"].as_bool(),
                }));
            }
        }
    }
    let gemini_rank = |id: &str| -> u8 {
        let low = id.to_ascii_lowercase();
        if low.starts_with("gemini-3") {
            0
        } else if low.starts_with("gemini-2.5-pro") {
            1
        } else if low.starts_with("gemini-2.5-flash") {
            2
        } else if low.starts_with("gemini-2.5") {
            3
        } else if low.starts_with("gemini-2.0") {
            4
        } else {
            5
        }
    };
    details.sort_by(|a, b| {
        let ia = a["id"].as_str().unwrap_or("");
        let ib = b["id"].as_str().unwrap_or("");
        gemini_rank(ia)
            .cmp(&gemini_rank(ib))
            .then_with(|| ia.cmp(ib))
    });
    if use_cache {
        cache_set(&ckey, json!({"models": details}), 300.0);
    }
    (200, details, None)
}
