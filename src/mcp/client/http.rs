//! Persistent HTTP MCP transport with session reuse, pinned client pooling, and retry-on-expiry.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;

use super::discovery::mcp_server_fingerprint;
use super::{action_payload_with_id, initialize_payload, MAX_MCP_MSG_BYTES};

const MAX_POOLED_HTTP_SESSIONS: usize = 32;
const HTTP_SESSION_TTL: Duration = Duration::from_secs(600);

struct HttpMcpSession {
    url: String,
    http: reqwest::Client,
    session_id: Option<String>,
    extra_headers: Vec<(String, String)>,
    next_id: i64,
    last_used: Instant,
}

fn extract_http_headers(server: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(obj) = server.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let name = k.trim();
            let val = v.as_str().unwrap_or("").trim();
            if name.is_empty() || val.is_empty() {
                continue;
            }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "host" | "content-length" | "transfer-encoding" | "connection"
            ) {
                continue;
            }
            out.push((name.to_string(), val.to_string()));
        }
    }
    out
}

fn apply_extra_headers(
    mut req: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

impl HttpMcpSession {
    async fn close(self) {
        if let Some(ref sid) = self.session_id {
            let req = apply_extra_headers(
                self.http
                    .delete(&self.url)
                    .timeout(Duration::from_secs(3))
                    .header("Mcp-Session-Id", sid),
                &self.extra_headers,
            );
            let _ = req.send().await;
        }
    }
}

struct PooledHttpEntry {
    session: Option<HttpMcpSession>,
    last_used: Instant,
}

type HttpPoolMap = HashMap<String, Arc<AsyncMutex<PooledHttpEntry>>>;
static HTTP_POOL: OnceLock<AsyncMutex<HttpPoolMap>> = OnceLock::new();

fn http_pool() -> &'static AsyncMutex<HttpPoolMap> {
    HTTP_POOL.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

async fn establish_http_session(server: &Value) -> Result<HttpMcpSession> {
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
    let http =
        crate::util::build_pinned_client(&validated_url, &addrs, Duration::from_secs(5), None)
            .map_err(|e| anyhow::anyhow!("MCP HTTP client error: {e}"))?;
    let url_str = validated_url.to_string();

    let extra_headers = extract_http_headers(server);
    let init_resp = apply_extra_headers(
        http.post(&url_str)
            .timeout(Duration::from_secs(10))
            .header("Accept", "application/json, text/event-stream")
            .json(&initialize_payload()),
        &extra_headers,
    )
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
    let mut notif_req = apply_extra_headers(
        http.post(&url_str)
            .timeout(Duration::from_secs(5))
            .header("Accept", "application/json, text/event-stream")
            .json(&notif),
        &extra_headers,
    );
    if let Some(ref sid) = session_id {
        notif_req = notif_req.header("Mcp-Session-Id", sid);
    }
    let _ = notif_req.send().await;

    Ok(HttpMcpSession {
        url: url_str,
        http,
        session_id,
        extra_headers,
        next_id: 2,
        last_used: Instant::now(),
    })
}

fn parse_mcp_http_body(body: &[u8], expected_id: i64) -> Result<Value> {
    let text = String::from_utf8_lossy(body);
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
                    if v["id"].as_i64() == Some(expected_id) {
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
            if v["id"].as_i64() == Some(expected_id) {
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

async fn send_http_action(
    sess: &mut HttpMcpSession,
    request_payload: Option<(&str, Value)>,
) -> std::result::Result<Value, (Option<u16>, anyhow::Error)> {
    let req_id = sess.next_id;
    sess.next_id = sess.next_id.saturating_add(1);
    let mut post = apply_extra_headers(
        sess.http
            .post(&sess.url)
            .timeout(Duration::from_secs(30))
            .header("Accept", "application/json, text/event-stream")
            .json(&action_payload_with_id(req_id, request_payload)),
        &sess.extra_headers,
    );
    if let Some(ref sid) = sess.session_id {
        post = post.header("Mcp-Session-Id", sid);
    }
    let mut resp = post.send().await.map_err(|e| (None, e.into()))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        return Err((
            Some(code),
            anyhow::anyhow!("MCP HTTP error (HTTP {})", resp.status()),
        ));
    }
    if resp.content_length().unwrap_or(0) > MAX_MCP_MSG_BYTES as u64 {
        return Err((None, anyhow::anyhow!("MCP HTTP response too large")));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| (None, e.into()))? {
        if body.len().saturating_add(chunk.len()) > MAX_MCP_MSG_BYTES {
            return Err((
                None,
                anyhow::anyhow!("MCP HTTP response exceeded {} bytes", MAX_MCP_MSG_BYTES),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    sess.last_used = Instant::now();
    parse_mcp_http_body(&body, req_id).map_err(|e| (None, e))
}

async fn get_or_insert_http_slot(fp: &str) -> Arc<AsyncMutex<PooledHttpEntry>> {
    let mut map = http_pool().lock().await;
    if let Some(existing) = map.get(fp) {
        return existing.clone();
    }
    if map.len() >= MAX_POOLED_HTTP_SESSIONS {
        let mut oldest: Option<(String, Instant)> = None;
        for (k, entry_arc) in map.iter() {
            if let Ok(g) = entry_arc.try_lock() {
                let ts = g.last_used;
                if oldest.as_ref().map(|(_, ots)| ts < *ots).unwrap_or(true) {
                    oldest = Some((k.clone(), ts));
                }
            }
        }
        if let Some((evict_k, _)) = oldest {
            if let Some(evicted) = map.remove(&evict_k) {
                tokio::spawn(async move {
                    let sess = evicted.lock().await.session.take();
                    if let Some(s) = sess {
                        s.close().await;
                    }
                });
            }
        }
    }
    let entry = Arc::new(AsyncMutex::new(PooledHttpEntry {
        session: None,
        last_used: Instant::now(),
    }));
    map.insert(fp.to_string(), entry.clone());
    entry
}

pub(super) async fn query_http_mcp(
    _client: &reqwest::Client,
    server: &Value,
    request_payload: Option<(&str, Value)>,
) -> Result<Value> {
    let fp = mcp_server_fingerprint(server);
    let slot = get_or_insert_http_slot(&fp).await;
    let mut entry = slot.lock().await;

    let reused = entry
        .session
        .as_ref()
        .map(|s| s.last_used.elapsed() < HTTP_SESSION_TTL)
        .unwrap_or(false);
    if !reused {
        if let Some(old) = entry.session.take() {
            old.close().await;
        }
        entry.session = Some(establish_http_session(server).await?);
    }

    let is_tool_call = request_payload.is_some();
    let first_payload = request_payload
        .as_ref()
        .map(|(name, args)| (*name, args.clone()));
    let res = match entry.session.as_mut() {
        Some(sess) => send_http_action(sess, first_payload).await,
        None => Err((None, anyhow::anyhow!("MCP HTTP session unavailable"))),
    };

    match res {
        Ok(v) => {
            entry.last_used = Instant::now();
            Ok(v)
        }
        Err((status_opt, err))
            if reused && (!is_tool_call || matches!(status_opt, Some(404) | Some(410))) =>
        {
            tracing::debug!(
                server = %server["id"].as_str().unwrap_or("mcp"),
                status = ?status_opt,
                error = %err,
                "pooled HTTP MCP call failed; re-initializing session once"
            );
            if let Some(old) = entry.session.take() {
                old.close().await;
            }
            let mut fresh = establish_http_session(server).await?;
            match send_http_action(&mut fresh, request_payload).await {
                Ok(v) => {
                    entry.session = Some(fresh);
                    entry.last_used = Instant::now();
                    Ok(v)
                }
                Err((_, e2)) => {
                    fresh.close().await;
                    Err(e2)
                }
            }
        }
        Err((_, err)) => {
            if let Some(old) = entry.session.take() {
                old.close().await;
            }
            Err(err)
        }
    }
}

pub async fn sweep_idle_http_mcp_sessions() {
    let entries: Vec<(String, Arc<AsyncMutex<PooledHttpEntry>>)> = {
        let map = http_pool().lock().await;
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let mut expired_keys = Vec::new();
    for (k, arc) in entries {
        if let Ok(mut g) = arc.try_lock() {
            if g.last_used.elapsed() >= HTTP_SESSION_TTL {
                if let Some(s) = g.session.take() {
                    s.close().await;
                }
                expired_keys.push(k);
            }
        }
    }
    if !expired_keys.is_empty() {
        let mut map = http_pool().lock().await;
        for k in expired_keys {
            let should_remove = map
                .get(&k)
                .and_then(|arc| arc.try_lock().ok().map(|g| g.session.is_none()))
                .unwrap_or(false);
            if should_remove {
                map.remove(&k);
            }
        }
    }
}

pub async fn shutdown_http_mcp_pool() {
    let drained: Vec<Arc<AsyncMutex<PooledHttpEntry>>> = {
        let mut map = http_pool().lock().await;
        map.drain().map(|(_, v)| v).collect()
    };
    for arc in drained {
        let sess = arc.lock().await.session.take();
        if let Some(s) = sess {
            s.close().await;
        }
    }
}
