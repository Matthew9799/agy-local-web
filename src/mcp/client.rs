use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::Command;

use super::registry::{is_blocked_mcp_env_key, list_servers};
use crate::db::Database;
use crate::util::lock_unpoison;

/// Active MCP tool handle used during an agent turn.
#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub exposed_name: String,
    pub remote_name: String,
    pub server: Value,
    pub openai_schema: Value,
}

#[derive(Debug, Clone)]
struct RawToolMeta {
    remote_name: String,
    description: String,
    params: Value,
}

const MCP_DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(300);
const MCP_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(10);
const MAX_MCP_MSG_BYTES: usize = 2 * 1024 * 1024;
const MAX_MCP_DESC_CHARS: usize = 1024;
const MAX_MCP_PARAMS_BYTES: usize = 32 * 1024;

fn sanitize_mcp_tool_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches(['_', '-']).to_string();
    if trimmed.is_empty() {
        "tool".to_string()
    } else {
        trimmed
    }
}

async fn shutdown_stdio_child(
    mut child: tokio::process::Child,
    child_pid: Option<u32>,
    pgid_guard: &mut ChildPgidGuard,
    stdin: Option<tokio::process::ChildStdin>,
) {
    drop(stdin);
    let exited = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
    if exited.is_ok() {
        pgid_guard.0 = None;
        return;
    }
    kill_child_pgid(child_pid);
    pgid_guard.0 = None;
    let _ = child.kill().await;
    let _ = child.wait().await;
}
type PerServerCache = Mutex<HashMap<String, (Instant, bool, String, Vec<RawToolMeta>)>>;
static MCP_DISCOVERY_CACHE: OnceLock<PerServerCache> = OnceLock::new();

const SAFE_STDIO_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "PYTHONPATH",
    "VIRTUAL_ENV",
];

fn kill_child_pgid(pid_opt: Option<u32>) {
    if let Some(pid) = pid_opt {
        unsafe {
            let p = pid as i32;
            if libc::kill(-p, libc::SIGKILL) != 0 {
                let _ = libc::kill(p, libc::SIGKILL);
            }
        }
    }
}

fn mcp_discovery_cache() -> &'static PerServerCache {
    MCP_DISCOVERY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_mcp_discovery_cache() {
    if let Some(c) = MCP_DISCOVERY_CACHE.get() {
        lock_unpoison(c).clear();
    }
}

fn initialize_payload() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "agy-local-web", "version": env!("CARGO_PKG_VERSION")}
        }
    })
}

fn action_payload(request_payload: Option<(&str, Value)>) -> Value {
    let (method, params) = match request_payload {
        Some((tname, targs)) => ("tools/call", json!({"name": tname, "arguments": targs})),
        None => ("tools/list", json!({})),
    };
    json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params})
}

struct ChildPgidGuard(Option<u32>);
impl Drop for ChildPgidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            kill_child_pgid(Some(pid));
        }
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    use tokio::io::AsyncBufReadExt;
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
            };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            total = total.saturating_add(take);
            if total > max_bytes {
                reader.consume(take);
                anyhow::bail!("MCP stdio line exceeded {} bytes", max_bytes);
            }
            buf.extend_from_slice(&avail[..pos]);
            reader.consume(take);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        let len = avail.len();
        total = total.saturating_add(len);
        if total > max_bytes {
            reader.consume(len);
            anyhow::bail!("MCP stdio line exceeded {} bytes", max_bytes);
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
}

async fn query_stdio_mcp(server: &Value, request_payload: Option<(&str, Value)>) -> Result<Value> {
    let cmd_str = server["command"].as_str().unwrap_or("");
    if cmd_str.is_empty() {
        anyhow::bail!("MCP server missing command");
    }
    let args: Vec<String> = server["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut cmd = Command::new(cmd_str);
    cmd.env_clear();
    for key in SAFE_STDIO_ENV_ALLOWLIST {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if super::registry::is_builtin_web_search_server(server) {
        if let Ok(key) = std::env::var("TAVILY_API_KEY") {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                cmd.env("TAVILY_API_KEY", trimmed);
            }
        }
    }
    if let Some(env_obj) = server["env"].as_object() {
        for (k, v) in env_obj {
            if is_blocked_mcp_env_key(k) {
                continue;
            }
            if let Some(vs) = v.as_str() {
                cmd.env(k, vs);
            }
        }
    }
    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    let mut pgid_guard = ChildPgidGuard(child_pid);
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdout missing"))?;
    let mut reader = BufReader::new(stdout);

    if let Err(e) = tokio::time::timeout(Duration::from_secs(5), async {
        stdin
            .write_all(format!("{}\n", initialize_payload()).as_bytes())
            .await?;
        stdin.flush().await
    })
    .await
    .map_err(|_| anyhow::anyhow!("MCP stdio initialize write timeout"))?
    {
        shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
        return Err(e.into());
    }
    let init_res = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ln) = read_bounded_line(&mut reader, MAX_MCP_MSG_BYTES).await? {
            if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                if v["id"].as_i64() == Some(1) {
                    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                        anyhow::bail!("MCP initialize error: {}", err);
                    }
                    return Ok(());
                }
            }
        }
        anyhow::bail!("MCP stdio closed during initialize")
    })
    .await;
    match init_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
            return Err(e);
        }
        Err(_) => {
            shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
            anyhow::bail!("MCP stdio initialize timeout");
        }
    }

    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
    let write_res = tokio::time::timeout(Duration::from_secs(5), async {
        stdin.write_all(format!("{}\n", notif).as_bytes()).await?;
        stdin
            .write_all(format!("{}\n", action_payload(request_payload)).as_bytes())
            .await?;
        stdin.flush().await
    })
    .await;
    if write_res.is_err() {
        shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
        anyhow::bail!("MCP stdio request write timeout");
    }
    if let Ok(Err(e)) = write_res {
        shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
        return Err(e.into());
    }

    let result = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(ln) = read_bounded_line(&mut reader, MAX_MCP_MSG_BYTES).await? {
            if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                if v["id"].as_i64() == Some(2) {
                    return Ok(v);
                }
            }
        }
        anyhow::bail!("MCP stdio closed without response")
    })
    .await;
    shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
    match result {
        Ok(inner) => inner,
        Err(_) => anyhow::bail!("MCP stdio timeout"),
    }
}

async fn query_http_mcp(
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

fn mcp_server_fingerprint(srv: &Value) -> String {
    json!({
        "id": srv["id"],
        "enabled": srv["enabled"],
        "transport": srv["transport"],
        "url": srv["url"],
        "command": srv["command"],
        "args": srv["args"],
        "env": srv["env"],
    })
    .to_string()
}

async fn probe_single_server(client: &reqwest::Client, srv: &Value) -> Option<Vec<RawToolMeta>> {
    let transport = srv["transport"].as_str().unwrap_or("stdio");
    let resp = if transport == "http" {
        query_http_mcp(client, srv, None).await.ok()?
    } else {
        query_stdio_mcp(srv, None).await.ok()?
    };
    let tools = resp["result"]["tools"].as_array()?;
    let mut out = Vec::with_capacity(tools.len());
    for t in tools {
        let Some(remote_name) = t["name"].as_str() else {
            continue;
        };
        let description = t["description"].as_str().unwrap_or("").to_string();
        let params = if t["inputSchema"].is_object() {
            t["inputSchema"].clone()
        } else {
            json!({"type": "object", "properties": {}})
        };
        out.push(RawToolMeta {
            remote_name: remote_name.to_string(),
            description,
            params,
        });
    }
    Some(out)
}

pub async fn discover_enabled_mcp_tools(
    client: &reqwest::Client,
    db: &Database,
    extra_ids: &[String],
) -> Vec<McpToolSpec> {
    discover_enabled_mcp_tools_checked(client, db, extra_ids)
        .await
        .0
}

/// Like [`discover_enabled_mcp_tools`], also returning how many enabled MCP
/// servers failed their discovery probe on this call so the golden-prefill
/// bake can avoid recording a clean hash from a partial tool inventory.
pub async fn discover_enabled_mcp_tools_checked(
    client: &reqwest::Client,
    db: &Database,
    extra_ids: &[String],
) -> (Vec<McpToolSpec>, usize) {
    let extra_set: HashSet<&str> = extra_ids.iter().map(|s| s.as_str()).collect();
    let servers: Vec<Value> = list_servers(db)
        .into_iter()
        .filter(|s| {
            if s["enabled"].as_bool().unwrap_or(false) {
                return true;
            }
            if s["source"].as_str().unwrap_or("") == "scanned" {
                return false;
            }
            s["id"]
                .as_str()
                .map(|id| extra_set.contains(id))
                .unwrap_or(false)
        })
        .collect();
    if servers.is_empty() {
        return (Vec::new(), 0);
    }

    let mut per_server_raw: Vec<Option<Vec<RawToolMeta>>> = vec![None; servers.len()];
    let mut to_probe: Vec<(usize, String, String, Value)> = Vec::new();
    let mut failed_enabled = 0usize;
    {
        let cache = lock_unpoison(mcp_discovery_cache());
        for (idx, srv) in servers.iter().enumerate() {
            let sid = srv["id"].as_str().unwrap_or("mcp").to_string();
            let fp = mcp_server_fingerprint(srv);
            if let Some((ts, ok, cached_fp, metas)) = cache.get(&sid) {
                let ttl = if *ok {
                    MCP_DISCOVERY_CACHE_TTL
                } else {
                    MCP_NEGATIVE_CACHE_TTL
                };
                if cached_fp == &fp && ts.elapsed() < ttl {
                    per_server_raw[idx] = Some(metas.clone());
                    if !*ok && srv["enabled"].as_bool().unwrap_or(false) && metas.is_empty() {
                        failed_enabled += 1;
                    }
                    continue;
                }
            }
            to_probe.push((idx, sid, fp, srv.clone()));
        }
    }

    if !to_probe.is_empty() {
        let probe_futs = to_probe
            .iter()
            .map(|(_, _, _, srv)| probe_single_server(client, srv));
        let results = futures_util::future::join_all(probe_futs).await;
        let mut cache = lock_unpoison(mcp_discovery_cache());
        let now = Instant::now();
        for ((idx, sid, fp, srv), res_opt) in to_probe.into_iter().zip(results) {
            if let Some(mut metas) = res_opt {
                metas.sort_by(|a, b| a.remote_name.cmp(&b.remote_name));
                cache.insert(sid, (now, true, fp, metas.clone()));
                per_server_raw[idx] = Some(metas);
            } else if let Some((_, _, prev_fp, prev_metas)) = cache.get(&sid).cloned() {
                if prev_fp == fp && !prev_metas.is_empty() {
                    // Preserve last-known-good tool schemas across transient
                    // probe failures so a single MCP hiccup never drops tools
                    // and blows away the LLM KV-cache prefix.
                    tracing::warn!(
                        server = %sid,
                        "MCP discovery probe failed; retaining {} cached tool schema(s) to preserve KV prefix",
                        prev_metas.len()
                    );
                    cache.insert(sid, (now, false, fp, prev_metas.clone()));
                    per_server_raw[idx] = Some(prev_metas);
                } else {
                    if srv["enabled"].as_bool().unwrap_or(false) {
                        failed_enabled += 1;
                    }
                    cache.insert(sid, (now, false, fp, Vec::new()));
                }
            } else {
                if srv["enabled"].as_bool().unwrap_or(false) {
                    failed_enabled += 1;
                }
                cache.insert(sid, (now, false, fp, Vec::new()));
            }
        }
    }

    let mut specs = Vec::new();
    let mut seen_names: HashSet<String> = [
        "read_file",
        "view_file",
        "list_directory",
        "list_dir",
        "find_file",
        "find_by_name",
        "search_directory",
        "grep_search",
        "edit_file",
        "replace_file_content",
        "patch_file",
        "create_file",
        "write_to_file",
        "delete_file",
        "remove_file",
        "run_command",
        "command_status",
        "send_command_input",
        "update_steps",
        "get_steps",
        "share_file",
        "ask_user",
        "invoke_subagent",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for (srv, metas_opt) in servers.into_iter().zip(per_server_raw) {
        let Some(metas) = metas_opt else {
            continue;
        };
        let sid = srv["id"].as_str().unwrap_or("mcp").to_string();
        for meta in metas {
            let safe_remote = sanitize_mcp_tool_name(&meta.remote_name);
            let safe_sid = sanitize_mcp_tool_name(&sid);
            let mut exposed = if seen_names.contains(&safe_remote.to_ascii_lowercase()) {
                let prefix_max = 63usize.saturating_sub(safe_remote.len());
                if prefix_max > 0 {
                    let prefix: String = safe_sid.chars().take(prefix_max).collect();
                    format!("{prefix}_{safe_remote}")
                } else {
                    safe_remote.clone()
                }
            } else {
                safe_remote.clone()
            };
            exposed = sanitize_mcp_tool_name(&exposed);
            if seen_names.contains(&exposed.to_ascii_lowercase()) {
                let base = exposed.clone();
                let mut n = 2usize;
                loop {
                    let suffix = format!("_{n}");
                    let stem_max = 64usize.saturating_sub(suffix.len());
                    let stem: String = base.chars().take(stem_max).collect();
                    let cand = sanitize_mcp_tool_name(&format!("{stem}{suffix}"));
                    if !seen_names.contains(&cand.to_ascii_lowercase()) {
                        exposed = cand;
                        break;
                    }
                    n += 1;
                }
            }
            seen_names.insert(exposed.to_ascii_lowercase());
            let description = crate::tools::truncate_chars(&meta.description, MAX_MCP_DESC_CHARS);
            let params = if serde_json::to_vec(&meta.params)
                .map(|b| b.len() <= MAX_MCP_PARAMS_BYTES)
                .unwrap_or(false)
            {
                meta.params
            } else {
                json!({"type": "object", "properties": {}})
            };
            specs.push(McpToolSpec {
                exposed_name: exposed.clone(),
                remote_name: meta.remote_name,
                server: srv.clone(),
                openai_schema: json!({
                    "type": "function",
                    "function": {
                        "name": exposed,
                        "description": description,
                        "parameters": params,
                    }
                }),
            });
        }
    }
    (specs, failed_enabled)
}

pub async fn call_mcp_tool(client: &reqwest::Client, spec: &McpToolSpec, args: Value) -> String {
    let transport = spec.server["transport"].as_str().unwrap_or("stdio");
    let resp_res = if transport == "http" {
        query_http_mcp(client, &spec.server, Some((&spec.remote_name, args))).await
    } else {
        query_stdio_mcp(&spec.server, Some((&spec.remote_name, args))).await
    };
    let raw_out = match resp_res {
        Ok(v) => {
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                format!("Error: MCP: {}", err)
            } else {
                let is_err = v["result"]["isError"].as_bool() == Some(true);
                let body = if let Some(arr) = v["result"]["content"].as_array() {
                    let parts: Vec<String> = arr
                        .iter()
                        .filter_map(|item| {
                            item["text"]
                                .as_str()
                                .map(String::from)
                                .or_else(|| Some(item.to_string()))
                        })
                        .collect();
                    if !parts.is_empty() {
                        parts.join("\n")
                    } else {
                        serde_json::to_string_pretty(&v["result"]).unwrap_or_else(|_| v.to_string())
                    }
                } else {
                    serde_json::to_string_pretty(&v["result"]).unwrap_or_else(|_| v.to_string())
                };
                if is_err && !body.starts_with("Error") {
                    format!("Error: MCP: {}", body)
                } else {
                    body
                }
            }
        }
        Err(e) => format!("Error: MCP: {}", e),
    };
    let clamped = crate::tools::truncate_chars(&raw_out, 48_000);
    static DEFANG_RX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let rx = DEFANG_RX.get_or_init(|| {
        regex::Regex::new(r"(?i)<\s*(/?)\s*(untrusted_mcp_output|tool_call|function|parameter)\b")
            .unwrap()
    });
    let safe_body = rx.replace_all(&clamped, "< $1$2");
    let raw_name = spec.server["name"].as_str().unwrap_or("mcp");
    let safe_name: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    format!(
        "<untrusted_mcp_output server=\"{}\">\n{}\n</untrusted_mcp_output>",
        safe_name, safe_body
    )
}
