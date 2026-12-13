use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use super::registry::list_servers;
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

const MCP_DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(60);
type PerServerCache = Mutex<HashMap<String, (Instant, String, Vec<RawToolMeta>)>>;
static MCP_DISCOVERY_CACHE: OnceLock<PerServerCache> = OnceLock::new();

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

async fn query_stdio_mcp(server: &Value, request_payload: Option<(&str, Value)>) -> Result<Value> {
    let cmd_str = server["command"].as_str().unwrap_or("");
    if cmd_str.is_empty() {
        anyhow::bail!("MCP server missing command");
    }
    let args: Vec<String> = server["args"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let mut cmd = Command::new(cmd_str);
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(env_obj) = server["env"].as_object() {
        for (k, v) in env_obj {
            if let Some(vs) = v.as_str() {
                cmd.env(k, vs);
            }
        }
    }
    let mut child = cmd.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdout missing"))?;
    let mut lines = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("{}\n", initialize_payload()).as_bytes())
        .await?;
    stdin.flush().await?;
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(ln)) = lines.next_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                if v["id"].as_i64() == Some(1) {
                    break;
                }
            }
        }
    })
    .await;

    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
    stdin.write_all(format!("{}\n", notif).as_bytes()).await?;
    stdin
        .write_all(format!("{}\n", action_payload(request_payload)).as_bytes())
        .await?;
    stdin.flush().await?;

    let result = tokio::time::timeout(Duration::from_secs(30), async {
        while let Ok(Some(ln)) = lines.next_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                if v["id"].as_i64() == Some(2) {
                    return Ok(v);
                }
            }
        }
        anyhow::bail!("MCP stdio closed without response")
    })
    .await;
    let _ = child.kill().await;
    match result {
        Ok(inner) => inner,
        Err(_) => anyhow::bail!("MCP stdio timeout"),
    }
}

async fn query_http_mcp(
    client: &reqwest::Client,
    server: &Value,
    request_payload: Option<(&str, Value)>,
) -> Result<Value> {
    let url = server["url"].as_str().unwrap_or("").trim();
    if url.is_empty() {
        anyhow::bail!("MCP HTTP server missing URL");
    }
    let init_resp = client
        .post(url)
        .timeout(Duration::from_secs(10))
        .header("Accept", "application/json, text/event-stream")
        .json(&initialize_payload())
        .send()
        .await?;
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let mut post = client
        .post(url)
        .timeout(Duration::from_secs(30))
        .header("Accept", "application/json, text/event-stream")
        .json(&action_payload(request_payload));
    if let Some(sid) = session_id {
        post = post.header("Mcp-Session-Id", sid);
    }
    let resp = post.send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("MCP HTTP error (HTTP {})", resp.status());
    }
    let text = resp.text().await?;
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return Ok(v);
    }
    for ln in text.lines() {
        if let Some(d) = ln.strip_prefix("data:") {
            if let Ok(v) = serde_json::from_str::<Value>(d.trim()) {
                if v.get("result").is_some() || v.get("error").is_some() {
                    return Ok(v);
                }
            }
        }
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
    let extra_set: HashSet<&str> = extra_ids.iter().map(|s| s.as_str()).collect();
    let servers: Vec<Value> = list_servers(db)
        .into_iter()
        .filter(|s| {
            s["enabled"].as_bool().unwrap_or(false)
                || s["id"].as_str().map(|id| extra_set.contains(id)).unwrap_or(false)
        })
        .collect();
    if servers.is_empty() {
        return Vec::new();
    }

    let mut per_server_raw: Vec<Option<Vec<RawToolMeta>>> = vec![None; servers.len()];
    let mut to_probe: Vec<(usize, String, String, Value)> = Vec::new();
    {
        let cache = lock_unpoison(mcp_discovery_cache());
        for (idx, srv) in servers.iter().enumerate() {
            let sid = srv["id"].as_str().unwrap_or("mcp").to_string();
            let fp = mcp_server_fingerprint(srv);
            if let Some((ts, cached_fp, metas)) = cache.get(&sid) {
                if cached_fp == &fp && ts.elapsed() < MCP_DISCOVERY_CACHE_TTL {
                    per_server_raw[idx] = Some(metas.clone());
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
        for ((idx, sid, fp, _), res_opt) in to_probe.into_iter().zip(results) {
            if let Some(metas) = res_opt {
                cache.insert(sid, (now, fp, metas.clone()));
                per_server_raw[idx] = Some(metas);
            }
        }
    }

    let mut specs = Vec::new();
    let mut seen_names = HashSet::new();
    for (srv, metas_opt) in servers.into_iter().zip(per_server_raw) {
        let Some(metas) = metas_opt else {
            continue;
        };
        let sid = srv["id"].as_str().unwrap_or("mcp").to_string();
        for meta in metas {
            let exposed = if seen_names.contains(&meta.remote_name) {
                format!("{}_{}", sid, meta.remote_name)
            } else {
                meta.remote_name.clone()
            };
            seen_names.insert(exposed.clone());
            specs.push(McpToolSpec {
                exposed_name: exposed.clone(),
                remote_name: meta.remote_name,
                server: srv.clone(),
                openai_schema: json!({
                    "type": "function",
                    "function": {
                        "name": exposed,
                        "description": meta.description,
                        "parameters": meta.params,
                    }
                }),
            });
        }
    }
    specs
}

pub async fn call_mcp_tool(client: &reqwest::Client, spec: &McpToolSpec, args: Value) -> String {
    let transport = spec.server["transport"].as_str().unwrap_or("stdio");
    let resp_res = if transport == "http" {
        query_http_mcp(client, &spec.server, Some((&spec.remote_name, args))).await
    } else {
        query_stdio_mcp(&spec.server, Some((&spec.remote_name, args))).await
    };
    match resp_res {
        Ok(v) => {
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                return format!("MCP Error: {}", err);
            }
            if let Some(arr) = v["result"]["content"].as_array() {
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
                    return parts.join("\n");
                }
            }
            serde_json::to_string_pretty(&v["result"]).unwrap_or_else(|_| v.to_string())
        }
        Err(e) => format!("MCP Error: {}", e),
    }
}
