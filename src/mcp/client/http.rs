//! HTTP MCP transport. Split 1:1 from `client.rs` (v5.22.0).

use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};

use super::{action_payload, initialize_payload, MAX_MCP_MSG_BYTES};

pub(super) async fn query_http_mcp(
    _client: &reqwest::Client,
    server: &Value,
    request_payload: Option<(&str, Value)>,
) -> Result<Value> {
    let url = server["url"].as_str().unwrap_or("").trim();
    if url.is_empty() {
        anyhow::bail!("MCP HTTP server missing URL");
    }
    let block_private = crate::util::env_truthy("AGY_MCP_BLOCK_PRIVATE");
    let (validated_url, addrs) =
        crate::util::validate_outbound_url_resolved_addrs(url, false, block_private)
            .await
            .map_err(|e| anyhow::anyhow!("MCP HTTP server URL rejected: {e}"))?;
    let host_non_ip = validated_url.host_str().is_some_and(|h| {
        h.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
    });
    if host_non_ip && addrs.is_empty() {
        anyhow::bail!("MCP HTTP server host failed DNS resolution (refusing unpinned fallback)");
    }
    let pinned_http =
        crate::util::build_pinned_client(&validated_url, &addrs, Duration::from_secs(5), None)
            .map_err(|e| anyhow::anyhow!("MCP HTTP client error: {e}"))?;
    let http = &pinned_http;
    let url = validated_url.as_str();

    let init_resp = http
        .post(url)
        .timeout(Duration::from_secs(10))
        .header("Accept", "application/json, text/event-stream")
        .json(&initialize_payload())
        .send()
        .await?;
    if !init_resp.status().is_success() {
        anyhow::bail!("MCP HTTP initialize failed (HTTP {})", init_resp.status());
    }
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
    let mut notif_req = http
        .post(url)
        .timeout(Duration::from_secs(5))
        .header("Accept", "application/json, text/event-stream")
        .json(&notif);
    if let Some(ref sid) = session_id {
        notif_req = notif_req.header("Mcp-Session-Id", sid);
    }
    let _ = notif_req.send().await;

    let mut post = http
        .post(url)
        .timeout(Duration::from_secs(30))
        .header("Accept", "application/json, text/event-stream")
        .json(&action_payload(request_payload));
    if let Some(ref sid) = session_id {
        post = post.header("Mcp-Session-Id", sid);
    }
    let mut resp = post.send().await?;
    if !resp.status().is_success() {
        if let Some(ref sid) = session_id {
            let _ = http
                .delete(url)
                .timeout(Duration::from_secs(3))
                .header("Mcp-Session-Id", sid)
                .send()
                .await;
        }
        anyhow::bail!("MCP HTTP error (HTTP {})", resp.status());
    }
    if resp.content_length().unwrap_or(0) > MAX_MCP_MSG_BYTES as u64 {
        anyhow::bail!("MCP HTTP response too large");
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_MCP_MSG_BYTES {
            anyhow::bail!("MCP HTTP response exceeded {} bytes", MAX_MCP_MSG_BYTES);
        }
        body.extend_from_slice(&chunk);
    }
    if let Some(ref sid) = session_id {
        let _ = http
            .delete(url)
            .timeout(Duration::from_secs(3))
            .header("Mcp-Session-Id", sid)
            .send()
            .await;
    }

    let text = String::from_utf8_lossy(&body);
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return Ok(v);
    }
    let mut event_data = Vec::new();
    let mut parsed_fallback = None;
    for raw_ln in text.lines() {
        let ln = raw_ln.trim_end_matches('\r');
        if ln.is_empty() {
            if !event_data.is_empty() {
                let payload = event_data.join("\n");
                event_data.clear();
                if let Ok(v) = serde_json::from_str::<Value>(payload.trim()) {
                    if v["id"].as_i64() == Some(2) {
                        return Ok(v);
                    }
                    if (v.get("result").is_some() || v.get("error").is_some())
                        && parsed_fallback.is_none()
                    {
                        parsed_fallback = Some(v);
                    }
                }
            }
        } else if let Some(d) = ln.strip_prefix("data:") {
            event_data.push(d.trim_start());
        }
    }
    if !event_data.is_empty() {
        let payload = event_data.join("\n");
        if let Ok(v) = serde_json::from_str::<Value>(payload.trim()) {
            if v["id"].as_i64() == Some(2) {
                return Ok(v);
            }
            if (v.get("result").is_some() || v.get("error").is_some()) && parsed_fallback.is_none()
            {
                parsed_fallback = Some(v);
            }
        }
    }
    if let Some(v) = parsed_fallback {
        return Ok(v);
    }
    anyhow::bail!("Unparseable MCP HTTP response")
}
