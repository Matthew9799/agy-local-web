use super::urls::{strata_base_url, no_redirect_client, strata_upstream_resolved};
use super::reasoning::{effective_api_key, is_placeholder_api_key};
use super::http::{http_json_with_headers, tcp_reachable};
use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use crate::cache::{cache_delete, cache_get, cache_set};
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
