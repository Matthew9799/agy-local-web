use std::collections::BTreeMap;
use std::sync::OnceLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use base64::Engine;
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cache::{cache_get, cache_set};
use crate::config::provider_presets;
use crate::db::Database;

static INTERNAL_TOKEN: OnceLock<String> = OnceLock::new();

/// Per-process CSPRNG bearer token for the internal loopback-only LLM retry
/// proxy (`/internal/llm/:token/v1/*path`).
///
/// SECURITY INVARIANT: This token is intentionally ephemeral (regenerated on
/// every restart, never persisted) because the handler rejects every non-loopback
/// peer (`!canonical_ip.is_loopback() -> 403`) in `src/server/proxy.rs`. Never
/// expose `/internal/llm/` through a reverse proxy or bind override.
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
    let u = url.trim();
    if u.is_empty() {
        return String::new();
    }
    let candidate = if u.contains("://") {
        u.to_string()
    } else {
        format!("http://{u}")
    };
    if let Ok(mut parsed) = reqwest::Url::parse(&candidate) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let norm_path = parsed.path().trim_end_matches('/').to_string();
        parsed.set_path(&norm_path);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    u.split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string()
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
        let raw_host = cfg["desktop"]["host"]
            .as_str()
            .unwrap_or("host.docker.internal")
            .trim();
        let host_unbracketed = raw_host.trim_matches(['[', ']']);
        let safe_host = if !host_unbracketed.is_empty()
            && !host_unbracketed
                .chars()
                .any(|c| matches!(c, '@' | '/' | '?' | '#') || c.is_whitespace() || c.is_control())
        {
            if host_unbracketed.parse::<std::net::Ipv6Addr>().is_ok() {
                format!("[{host_unbracketed}]")
            } else {
                raw_host.to_string()
            }
        } else {
            String::new()
        };
        let safe_port = cfg["desktop"]["port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0)
            .unwrap_or(1234);
        let fallback_direct = if safe_host.is_empty() {
            String::new()
        } else {
            format!("http://{safe_host}:{safe_port}/v1")
        };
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

pub async fn list_provider_models(
    client: &reqwest::Client,
    provider_type: &str,
    base_url: &str,
    api_key: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_secs: f64,
    db: Option<&Database>,
) -> Value {
    crate::engines::list_engine_models(
        client,
        provider_type,
        base_url,
        api_key,
        extra_headers,
        timeout_secs,
        db,
    )
    .await
}

pub async fn get_unified_status(client: &reqwest::Client, cfg: &Value, gemini_key: &str) -> Value {
    get_unified_status_impl(client, cfg, gemini_key, None, false).await
}

/// DB-aware variant: live probes persist reasoning caps, idle polls restore
/// last-live caps from `model_reasoning_caps` instead of heuristic defaults.
pub async fn get_unified_status_with_db(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
    db: Option<&Database>,
    force: bool,
) -> Value {
    get_unified_status_impl(client, cfg, gemini_key, db, force).await
}

/// `force = true` bypasses the (short) status cache and always probes live.
/// The frontend uses this when it previously saw an offline/standby dot so
/// recovery is reflected on the very next poll.
pub async fn get_unified_status_fresh(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
) -> Value {
    get_unified_status_impl(client, cfg, gemini_key, None, true).await
}

/// DB-aware `force` variant used by the HTTP status handler.
pub async fn get_unified_status_fresh_with_db(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
    db: Option<&Database>,
) -> Value {
    get_unified_status_impl(client, cfg, gemini_key, db, true).await
}

async fn get_unified_status_impl(
    client: &reqwest::Client,
    cfg: &Value,
    gemini_key: &str,
    db: Option<&Database>,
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

    let out = crate::engines::probe_engine_status(client, cfg, gemini_key, db).await;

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
