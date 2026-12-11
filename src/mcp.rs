use anyhow::Result;
use crate::config::{get_default_workspaces, get_scripts_dir, in_docker};
use crate::db::Database;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

const REGISTRY_KEY: &str = "mcp_registry";
const SCAN_DIRS_KEY: &str = "mcp_scan_dirs";

pub fn default_scan_dirs() -> Vec<String> {
    let mut dirs = Vec::new();
    for w in get_default_workspaces() {
        if !w.is_empty() && Path::new(&w).is_dir() && !dirs.contains(&w) {
            dirs.push(w);
        }
    }
    if let Some(sd) = get_scripts_dir() {
        let s = sd.to_string_lossy().to_string();
        if !dirs.contains(&s) {
            dirs.push(s);
        }
    }
    if dirs.is_empty() {
        dirs.push("/workspace".to_string());
    }
    dirs
}

pub fn get_scan_dirs(db: &Database) -> Vec<String> {
    if let Some(Value::Array(arr)) = db.get_setting(SCAN_DIRS_KEY) {
        return arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
    }
    default_scan_dirs()
}

pub fn set_scan_dirs(db: &Database, dirs: &[String]) -> Vec<String> {
    let mut cleaned = Vec::new();
    for d in dirs {
        let s = d.trim().to_string();
        if !s.is_empty() && !cleaned.contains(&s) {
            cleaned.push(s);
        }
    }
    let _ = db.set_setting(SCAN_DIRS_KEY, &json!(cleaned));
    cleaned
}

fn slugify(val: &str) -> String {
    let re = Regex::new(r"[^a-zA-Z0-9_-]+").unwrap();
    let lower = val.trim().to_lowercase();
    let s = re.replace_all(&lower, "-").trim_matches('-').to_string();
    let clipped: String = s.chars().take(48).collect();
    if clipped.is_empty() { "mcp-server".to_string() } else { clipped }
}

pub fn normalize_server(raw: &Value) -> Value {
    let mut transport = raw["transport"]
        .as_str()
        .or_else(|| raw["kind"].as_str())
        .unwrap_or_else(|| if raw["url"].as_str().map(|s| !s.trim().is_empty()).unwrap_or(false) { "http" } else { "stdio" })
        .trim()
        .to_lowercase();
    if transport != "stdio" && transport != "http" {
        transport = "stdio".to_string();
    }
    let name = raw["name"]
        .as_str()
        .or_else(|| raw["label"].as_str())
        .or_else(|| raw["id"].as_str())
        .unwrap_or("MCP Server")
        .trim()
        .to_string();
    let sid = slugify(raw["id"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(&name));
    let args: Vec<String> = match &raw["args"] {
        Value::Array(arr) => arr.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).collect(),
        Value::String(s) => s.split_whitespace().map(String::from).collect(),
        _ => Vec::new(),
    };
    let mut env_clean = serde_json::Map::new();
    if let Some(obj) = raw["env"].as_object() {
        for (k, v) in obj {
            if !k.trim().is_empty() {
                env_clean.insert(k.clone(), json!(v.as_str().map(String::from).unwrap_or_else(|| v.to_string())));
            }
        }
    }
    json!({
        "id": sid,
        "name": name,
        "transport": transport,
        "command": raw["command"].as_str().unwrap_or("").trim(),
        "args": args,
        "url": raw["url"].as_str().unwrap_or("").trim(),
        "env": Value::Object(env_clean),
        "description": raw["description"].as_str().unwrap_or("").trim(),
        "enabled": raw["enabled"].as_bool().unwrap_or(false),
        "source": raw["source"].as_str().unwrap_or("manual").trim(),
        "source_path": raw["source_path"].as_str().unwrap_or("").trim(),
    })
}

fn env_truthy(key: &str) -> bool {
    matches!(
        std::env::var(key).unwrap_or_default().trim().to_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

fn which_exists(bin: &str) -> bool {
    std::env::var("PATH")
        .ok()
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

pub fn seed_defaults() -> Vec<Value> {
    let mut items = Vec::new();
    let audit_path = std::env::var("AGY_AUDIT_MCP_PATH").unwrap_or_else(|_| "/home/matt/audit_mcp.py".to_string());
    if Path::new(&audit_path).exists() {
        items.push(normalize_server(&json!({
            "id": "audit",
            "name": "Server Audit MCP",
            "transport": "stdio",
            "command": "python3",
            "args": [audit_path],
            "description": "Docker, systemd, disk & host diagnostics",
            "enabled": false,
            "source": "builtin",
            "source_path": audit_path,
        })));
    }
    let emailer_path = std::env::var("AGY_EMAILER_MCP_PATH").unwrap_or_else(|_| "/home/matt/emailer_mcp.py".to_string());
    if Path::new(&emailer_path).exists() {
        items.push(normalize_server(&json!({
            "id": "emailer",
            "name": "Gmail Emailer",
            "transport": "stdio",
            "command": "python3",
            "args": [emailer_path],
            "description": "Email Matt via Gmail SMTP: send_email, preview_email, mailer_status, mailer_log",
            "enabled": env_truthy("AGY_ENABLE_EMAILER"),
            "source": "builtin",
            "source_path": emailer_path,
        })));
    }
    let search_path = std::env::var("AGY_WEB_SEARCH_MCP_PATH").unwrap_or_else(|_| "/home/matt/web_search_mcp.py".to_string());
    if Path::new(&search_path).exists() {
        let searx_url = std::env::var("AGY_SEARXNG_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| if in_docker() { "http://searxng:8080".to_string() } else { "http://localhost:8080".to_string() });
        items.push(normalize_server(&json!({
            "id": "web_search",
            "name": "Web Search (SearXNG)",
            "transport": "stdio",
            "command": "python3",
            "args": [search_path],
            "env": {"SEARXNG_URL": searx_url},
            "description": "Local SearXNG search + page fetch: web_search, web_fetch, search_engines, search_history",
            "enabled": env_truthy("AGY_ENABLE_WEB_SEARCH"),
            "source": "builtin",
            "source_path": search_path,
        })));
    }
    let notes_path = std::env::var("AGY_AGENT_NOTES_MCP_PATH").unwrap_or_else(|_| "/home/matt/agent_notes_mcp.py".to_string());
    if Path::new(&notes_path).exists() {
        items.push(normalize_server(&json!({
            "id": "agent_notes",
            "name": "Agent Notes & Secrets",
            "transport": "stdio",
            "command": "python3",
            "args": [notes_path],
            "description": "SQLite-backed durable memory and Fernet encrypted secrets",
            "enabled": env_truthy("AGY_ENABLE_AGENT_NOTES"),
            "source": "builtin",
            "source_path": notes_path,
        })));
    }
    if which_exists("npx") {
        items.push(normalize_server(&json!({
            "id": "memory",
            "name": "Knowledge Graph Memory",
            "transport": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-memory"],
            "description": "@modelcontextprotocol/server-memory",
            "enabled": false,
            "source": "builtin",
        })));
    }
    if env_truthy("AGY_ENABLE_OVERSEERR") || std::env::var("AGY_OVERSEERR_URL").map(|s| !s.trim().is_empty()).unwrap_or(false) {
        let url = std::env::var("AGY_OVERSEERR_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("http://{}:8085/mcp", if in_docker() { "host.docker.internal" } else { "127.0.0.1" }));
        items.push(normalize_server(&json!({
            "id": "overseerr",
            "name": "Overseerr MCP",
            "transport": "http",
            "url": url,
            "description": "Media requests & availability",
            "enabled": false,
            "source": "builtin",
        })));
    }
    items
}

pub fn list_servers(db: &Database) -> Vec<Value> {
    if let Some(Value::Array(arr)) = db.get_setting(REGISTRY_KEY) {
        return arr.iter().filter(|x| x.is_object()).map(normalize_server).collect();
    }
    let seeded = seed_defaults();
    let _ = db.set_setting(REGISTRY_KEY, &Value::Array(seeded.clone()));
    seeded
}

pub fn save_servers(db: &Database, servers: &[Value]) -> Vec<Value> {
    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    for raw in servers {
        let s = normalize_server(raw);
        let sid = s["id"].as_str().unwrap_or("").to_string();
        by_id.insert(sid, s);
    }
    let out: Vec<Value> = by_id.into_values().collect();
    let _ = db.set_setting(REGISTRY_KEY, &Value::Array(out.clone()));
    out
}

pub fn upsert_server(db: &Database, raw: &Value) -> Value {
    let item = normalize_server(raw);
    let sid = item["id"].as_str().unwrap_or("");
    let mut servers = list_servers(db);
    if let Some(pos) = servers.iter().position(|s| s["id"].as_str() == Some(sid)) {
        servers[pos] = item.clone();
    } else {
        servers.push(item.clone());
    }
    save_servers(db, &servers);
    item
}

pub fn set_server_enabled(db: &Database, sid: &str, enabled: bool) -> Option<Value> {
    let mut servers = list_servers(db);
    let mut target = None;
    for s in &mut servers {
        if s["id"].as_str() == Some(sid) {
            s["enabled"] = json!(enabled);
            target = Some(s.clone());
            break;
        }
    }
    if target.is_some() {
        save_servers(db, &servers);
    }
    target
}

pub fn delete_server(db: &Database, sid: &str) -> bool {
    let servers = list_servers(db);
    let orig_len = servers.len();
    let kept: Vec<Value> = servers.into_iter().filter(|s| s["id"].as_str() != Some(sid)).collect();
    if kept.len() == orig_len {
        return false;
    }
    save_servers(db, &kept);
    true
}

pub fn import_mcp_json_config(data: &Value, source_path: &str, auto_enable: bool) -> Vec<Value> {
    let block = data.get("mcpServers").and_then(|v| v.as_object()).or_else(|| data.as_object());
    let Some(map) = block else {
        return Vec::new();
    };
    let fname = Path::new(source_path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let mut imported = Vec::new();
    for (k, val) in map {
        let Some(obj) = val.as_object() else { continue };
        let has_cmd = obj.get("command").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false);
        let has_url = obj.get("url").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false);
        if !has_cmd && !has_url {
            continue;
        }
        let desc = obj
            .get("description")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| if !source_path.is_empty() { format!("Imported from {}", fname) } else { "Imported JSON".to_string() });
        imported.push(normalize_server(&json!({
            "id": k,
            "name": obj.get("name").and_then(|v| v.as_str()).unwrap_or(k),
            "transport": if has_url { "http" } else { "stdio" },
            "command": obj.get("command").and_then(|v| v.as_str()).unwrap_or(""),
            "args": obj.get("args").cloned().unwrap_or_else(|| json!([])),
            "url": obj.get("url").and_then(|v| v.as_str()).unwrap_or(""),
            "env": obj.get("env").cloned().unwrap_or_else(|| json!({})),
            "description": desc,
            "enabled": auto_enable,
            "source": if !source_path.is_empty() { "scanned" } else { "manual" },
            "source_path": source_path,
        })));
    }
    imported
}

fn looks_like_mcp_script(fp: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(fp) else {
        return false;
    };
    let head: String = raw.chars().take(4096).collect();
    ["FastMCP", "from mcp", "import mcp", "@modelcontextprotocol/sdk", "McpServer", "mcp.server"]
        .iter()
        .any(|m| head.contains(m))
}

pub fn scan_directories(db: &Database, dirs_opt: Option<&[String]>, max_depth: usize) -> Value {
    let scan_list: Vec<String> = dirs_opt
        .map(|d| d.to_vec())
        .unwrap_or_else(|| get_scan_dirs(db));
    let mut existing = list_servers(db);
    let mut existing_ids: HashSet<String> = existing.iter().filter_map(|s| s["id"].as_str().map(String::from)).collect();
    let mut existing_paths: HashSet<String> = existing
        .iter()
        .filter_map(|s| s["source_path"].as_str().filter(|p| !p.is_empty()).map(String::from))
        .collect();
    let skip_dirs: HashSet<&str> = [".git", "node_modules", "__pycache__", ".venv", "venv", "dist", "build", ".cache"]
        .into_iter()
        .collect();
    let mut discovered = Vec::new();

    for d_str in &scan_list {
        let root = Path::new(d_str);
        if !root.is_dir() {
            continue;
        }
        let walker = walkdir::WalkDir::new(root)
            .max_depth(max_depth + 1)
            .into_iter()
            .filter_entry(|e| {
                let fname = e.file_name().to_string_lossy();
                !(e.depth() > 0 && e.file_type().is_dir() && (fname.starts_with('.') || skip_dirs.contains(fname.as_ref())))
            });
        for entry in walker.flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let fp = entry.path();
            let low = entry.file_name().to_string_lossy().to_lowercase();
            if matches!(low.as_str(), "mcp.json" | ".mcp.json" | "mcp_servers.json" | "mcp-config.json") {
                if let Ok(raw) = std::fs::read_to_string(fp) {
                    if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                        discovered.extend(import_mcp_json_config(&parsed, &fp.to_string_lossy(), false));
                    }
                }
            } else if low.contains("mcp")
                && (low.ends_with(".py") || low.ends_with(".js") || low.ends_with(".mjs"))
                && looks_like_mcp_script(fp)
            {
                {
                    let cmd = if low.ends_with(".py") { "python3" } else { "node" };
                    let stem = fp.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    let nice_name = stem.replace(['_', '-'], " ");
                    discovered.push(normalize_server(&json!({
                        "id": stem,
                        "name": nice_name,
                        "transport": "stdio",
                        "command": cmd,
                        "args": [fp.to_string_lossy()],
                        "description": format!("Auto-discovered MCP script ({})", fp.display()),
                        "enabled": false,
                        "source": "scanned",
                        "source_path": fp.to_string_lossy(),
                    })));
                }
            }
        }
    }

    let mut added = Vec::new();
    for item in &discovered {
        let sid = item["id"].as_str().unwrap_or("");
        let sp = item["source_path"].as_str().unwrap_or("");
        if !existing_ids.contains(sid) && (sp.is_empty() || !existing_paths.contains(sp)) {
            existing.push(item.clone());
            existing_ids.insert(sid.to_string());
            if !sp.is_empty() {
                existing_paths.insert(sp.to_string());
            }
            added.push(item.clone());
        }
    }
    if !added.is_empty() {
        save_servers(db, &existing);
    }

    json!({
        "scanned_dirs": scan_list,
        "found_count": discovered.len(),
        "added_count": added.len(),
        "added": added,
        "servers": existing,
    })
}

/// Active MCP tool handle used during an agent turn: maps exposed tool names to server + remote tool name.
#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub exposed_name: String,
    pub remote_name: String,
    pub server: Value,
    pub openai_schema: Value,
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
        .stderr(Stdio::null());
    if let Some(env_obj) = server["env"].as_object() {
        for (k, v) in env_obj {
            if let Some(vs) = v.as_str() {
                cmd.env(k, vs);
            }
        }
    }
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("stdout missing"))?;
    let mut lines = BufReader::new(stdout).lines();

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "agy-local-web", "version": env!("CARGO_PKG_VERSION")}
        }
    });
    stdin.write_all(format!("{}\n", init_req).as_bytes()).await?;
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

    let (method, params) = match request_payload {
        Some((tname, targs)) => ("tools/call", json!({"name": tname, "arguments": targs})),
        None => ("tools/list", json!({})),
    };
    let req2 = json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params});
    stdin.write_all(format!("{}\n", req2).as_bytes()).await?;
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

async fn query_http_mcp(client: &reqwest::Client, server: &Value, request_payload: Option<(&str, Value)>) -> Result<Value> {
    let url = server["url"].as_str().unwrap_or("").trim();
    if url.is_empty() {
        anyhow::bail!("MCP HTTP server missing URL");
    }
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "agy-local-web", "version": env!("CARGO_PKG_VERSION")}
        }
    });
    let init_resp = client
        .post(url)
        .timeout(Duration::from_secs(10))
        .header("Accept", "application/json, text/event-stream")
        .json(&init_req)
        .send()
        .await?;
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let (method, params) = match request_payload {
        Some((tname, targs)) => ("tools/call", json!({"name": tname, "arguments": targs})),
        None => ("tools/list", json!({})),
    };
    let req2 = json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params});
    let mut post = client
        .post(url)
        .timeout(Duration::from_secs(30))
        .header("Accept", "application/json, text/event-stream")
        .json(&req2);
    if let Some(sid) = session_id {
        post = post.header("Mcp-Session-Id", sid);
    }
    let resp = post.send().await?;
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

/// v5.3.5: TTL cache for MCP tool discovery. Discovery previously ran on EVERY
/// turn step, spawning each enabled stdio server and paying a full
/// initialize + tools/list handshake per step — seconds of dead latency per
/// step in MCP-enabled conversations. The cache keys on the ordered set of
/// server ids + their config JSON so ANY registry mutation (add/edit/delete/
/// enable/disable/import) changes the key and forces fresh discovery while
/// leaving steady-state turns on the cached list.
const MCP_DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(60);
type McpDiscoveryCache = Mutex<Option<(Instant, String, Vec<McpToolSpec>)>>;
static MCP_DISCOVERY_CACHE: OnceLock<McpDiscoveryCache> = OnceLock::new();

fn mcp_discovery_cache() -> &'static McpDiscoveryCache {
    MCP_DISCOVERY_CACHE.get_or_init(|| Mutex::new(None))
}

/// Drop the cached discovery results. Called on every MCP registry mutation so
/// the next turn discovers fresh specs (stale specs would keep dead servers in
/// the tool schema or hide newly added tools).
pub fn invalidate_mcp_discovery_cache() {
    if let Some(c) = MCP_DISCOVERY_CACHE.get() {
        *c.lock().unwrap() = None;
    }
}

fn mcp_server_fingerprint(srv: &Value) -> Value {
    json!({
        "id": srv["id"],
        "enabled": srv["enabled"],
        "transport": srv["transport"],
        "url": srv["url"],
        "command": srv["command"],
        "args": srv["args"],
        "env": srv["env"],
        "cwd": srv["cwd"],
        "headers": srv["headers"],
    })
}

pub async fn discover_enabled_mcp_tools(client: &reqwest::Client, db: &Database, extra_ids: &[String]) -> Vec<McpToolSpec> {
    let extra_set: HashSet<&str> = extra_ids.iter().map(|s| s.as_str()).collect();
    let servers: Vec<Value> = list_servers(db)
        .into_iter()
        .filter(|s| {
            s["enabled"].as_bool().unwrap_or(false)
                || s["id"].as_str().map(|id| extra_set.contains(id)).unwrap_or(false)
        })
        .collect();
    // v5.3.5: serve from the TTL cache when the fingerprint is unchanged.
    let mut fp_parts: Vec<String> = servers.iter().map(|srv| mcp_server_fingerprint(srv).to_string()).collect();
    fp_parts.push(serde_json::to_string(&extra_ids).unwrap_or_default());
    let fingerprint = fp_parts.join("|");
    {
        let cache = mcp_discovery_cache();
        if let Some((ts, key, specs)) = cache.lock().unwrap().as_ref() {
            if key == &fingerprint && ts.elapsed() < MCP_DISCOVERY_CACHE_TTL {
                return specs.clone();
            }
        }
    }
    let specs = discover_mcp_tools_uncached(client, servers).await;
    *mcp_discovery_cache().lock().unwrap() = Some((Instant::now(), fingerprint, specs.clone()));
    specs
}

async fn discover_mcp_tools_uncached(client: &reqwest::Client, servers: Vec<Value>) -> Vec<McpToolSpec> {
    let mut specs = Vec::new();
    let mut seen_names = HashSet::new();
    for srv in servers {
        let sid = srv["id"].as_str().unwrap_or("mcp");
        let transport = srv["transport"].as_str().unwrap_or("stdio");
        let resp_res = if transport == "http" {
            query_http_mcp(client, &srv, None).await
        } else {
            query_stdio_mcp(&srv, None).await
        };
        let Ok(resp) = resp_res else {
            continue;
        };
        if let Some(tools) = resp["result"]["tools"].as_array() {
            for t in tools {
                let Some(remote_name) = t["name"].as_str() else { continue };
                let exposed = if seen_names.contains(remote_name) {
                    format!("{}_{}", sid, remote_name)
                } else {
                    remote_name.to_string()
                };
                seen_names.insert(exposed.clone());
                let desc = t["description"].as_str().unwrap_or("");
                let params = if t["inputSchema"].is_object() {
                    t["inputSchema"].clone()
                } else {
                    json!({"type": "object", "properties": {}})
                };
                specs.push(McpToolSpec {
                    exposed_name: exposed.clone(),
                    remote_name: remote_name.to_string(),
                    server: srv.clone(),
                    openai_schema: json!({
                        "type": "function",
                        "function": {
                            "name": exposed,
                            "description": desc,
                            "parameters": params,
                        }
                    }),
                });
            }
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
                    .filter_map(|item| item["text"].as_str().map(String::from).or_else(|| Some(item.to_string())))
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
