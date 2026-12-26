use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

use crate::config::{get_default_workspaces, get_scripts_dir, in_docker, which_exists};
use crate::db::Database;
use crate::util::{env_truthy, json_string_map, lock_unpoison, slugify};

const REGISTRY_KEY: &str = "mcp_registry";
const SCAN_DIRS_KEY: &str = "mcp_scan_dirs";
static REGISTRY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub(crate) fn reg_lock() -> &'static Mutex<()> {
    REGISTRY_LOCK.get_or_init(|| Mutex::new(()))
}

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

fn slugify_server_id(val: &str) -> String {
    let s = slugify(val, 48);
    if s.is_empty() {
        "mcp-server".to_string()
    } else {
        s
    }
}

pub(crate) fn is_blocked_mcp_env_key(k: &str) -> bool {
    matches!(
        k.to_ascii_uppercase().as_str(),
        "LD_PRELOAD"
            | "LD_LIBRARY_PATH"
            | "LD_AUDIT"
            | "DYLD_INSERT_LIBRARIES"
            | "DYLD_LIBRARY_PATH"
            | "PATH"
            | "HOME"
            | "TMPDIR"
            | "PYTHONPATH"
            | "PYTHONSTARTUP"
            | "PYTHONHOME"
            | "PYTHONUSERBASE"
            | "NODE_OPTIONS"
            | "NODE_PATH"
            | "NODE_EXTRA_CA_CERTS"
            | "SSL_CERT_FILE"
            | "SSL_CERT_DIR"
            | "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "ALL_PROXY"
            | "GIT_SSH_COMMAND"
            | "GIT_CONFIG_GLOBAL"
            | "CARGO_BUILD_RUSTC_WRAPPER"
            | "BASH_ENV"
            | "ENV"
            | "SHELLOPTS"
            | "PS4"
            | "ZDOTDIR"
            | "PERL5OPT"
            | "PERL5LIB"
            | "RUBYOPT"
            | "RUBYLIB"
            | "GCONV_PATH"
            | "IFS"
            | "LD_DEBUG"
            | "LD_DEBUG_OUTPUT"
            | "PYTHONBREAKPOINT"
            | "GIT_EXEC_PATH"
            | "GIT_CONFIG_COUNT"
            | "GIT_CONFIG_KEY_0"
            | "GIT_CONFIG_VALUE_0"
            | "OPENSSL_CONF"
            | "NPM_CONFIG_SCRIPT_SHELL"
            | "NPM_CONFIG_USERCONFIG"
            | "CARGO_HOME"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "JAVA_TOOL_OPTIONS"
            | "_JAVA_OPTIONS"
            | "JDK_JAVA_OPTIONS"
            | "VIRTUAL_ENV"
            | "WGETRC"
            | "CURL_HOME"
    ) || k.to_ascii_uppercase().starts_with("GIT_CONFIG_KEY_")
        || k.to_ascii_uppercase().starts_with("GIT_CONFIG_VALUE_")
}

pub fn normalize_server(raw: &Value) -> Value {
    let mut transport = raw["transport"]
        .as_str()
        .or_else(|| raw["kind"].as_str())
        .unwrap_or_else(|| {
            if raw["url"]
                .as_str()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                "http"
            } else {
                "stdio"
            }
        })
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
    let sid = slugify_server_id(
        raw["id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&name),
    );
    let args: Vec<String> = match &raw["args"] {
        Value::Array(arr) => arr
            .iter()
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect(),
        Value::String(s) => s.split_whitespace().map(String::from).collect(),
        _ => Vec::new(),
    };
    let mut env_clean = json_string_map(&raw["env"]);
    env_clean.retain(|k, _| !is_blocked_mcp_env_key(k));
    let mut headers_clean = json_string_map(&raw["headers"]);
    headers_clean.retain(|k, _| {
        !matches!(
            k.trim().to_ascii_lowercase().as_str(),
            "host" | "content-length" | "transfer-encoding" | "connection"
        )
    });
    let mut out = json!({
        "id": sid,
        "name": name,
        "transport": transport,
        "command": raw["command"].as_str().unwrap_or("").trim(),
        "args": args,
        "url": raw["url"].as_str().unwrap_or("").trim(),
        "env": env_clean,
        "description": raw["description"].as_str().unwrap_or("").trim(),
        "enabled": raw["enabled"].as_bool().unwrap_or(false),
        "source": raw["source"].as_str().unwrap_or("manual").trim(),
        "source_path": raw["source_path"].as_str().unwrap_or("").trim(),
    });
    if !headers_clean.is_empty() {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("headers".to_string(), json!(headers_clean));
        }
    }
    out
}

pub fn seed_defaults() -> Vec<Value> {
    let mut items = Vec::new();
    // Review fix (P2): no machine-specific fallback paths — builtin MCP scripts
    // are only discovered via an explicit *_MCP_PATH env var, optionally under
    // AGY_SCRIPTS_DIR. A missing env var simply means the server is not seeded.
    let scripts_dir = crate::config::get_scripts_dir();
    let env_path = |key: &str, filename: &str| -> Option<String> {
        let direct = std::env::var(key)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        direct.or_else(|| {
            let dir = scripts_dir.as_ref()?;
            let p = dir.join(filename);
            if p.is_file() {
                Some(p.display().to_string())
            } else {
                None
            }
        })
    };
    let audit_path =
        env_path("AGY_AUDIT_MCP_PATH", "audit_mcp.py").filter(|p| Path::new(p).exists());
    if let Some(audit_path) = audit_path {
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
    let emailer_path =
        env_path("AGY_EMAILER_MCP_PATH", "emailer_mcp.py").filter(|p| Path::new(p).exists());
    if let Some(emailer_path) = emailer_path {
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
    let search_path =
        env_path("AGY_WEB_SEARCH_MCP_PATH", "web_search_mcp.py").filter(|p| Path::new(p).exists());
    if let Some(search_path) = search_path {
        let searx_url = std::env::var("AGY_SEARXNG_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if in_docker() {
                    "http://searxng:8080".to_string()
                } else {
                    "http://localhost:8080".to_string()
                }
            });
        // Tavily (optional): when TAVILY_API_KEY is set on the app process it is
        // forwarded to the MCP child; when unset, the child falls back to
        // ~/.tavily/config.json (the `tvly login` location) if it is visible
        // on the mounted home dir. Either way, the default backend is
        // Tavily (override with WEB_SEARCH_DEFAULT); the seed is never
        // auto-enabled by the key alone — AGY_ENABLE_WEB_SEARCH still gates it.
        let mut search_env = serde_json::Map::new();
        search_env.insert("SEARXNG_URL".to_string(), json!(searx_url));
        // Forward TAVILY_API_KEY dynamically at spawn time in mcp/client.rs
        // rather than persisting it in plaintext inside Postgres settings.
        if let Ok(user) = std::env::var("AGY_HOST_USER") {
            let trimmed = user.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 64
                && trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                && !trimmed.starts_with('-')
            {
                search_env.insert("AGY_HOST_USER".to_string(), json!(trimmed));
            }
        }
        items.push(normalize_server(&json!({
            "id": "web_search",
            "name": "Web Search (SearXNG/Tavily)",
            "transport": "stdio",
            "command": "python3",
            "args": [search_path],
            "env": Value::Object(search_env),
            "description": "Web search + page fetch: web_search, web_fetch, search_engines, search_history (SearXNG local, Tavily when a key is configured)",
            "enabled": env_truthy("AGY_ENABLE_WEB_SEARCH"),
            "source": "builtin",
            "source_path": search_path,
        })));
    }
    let notes_path = env_path("AGY_AGENT_NOTES_MCP_PATH", "agent_notes_mcp.py")
        .filter(|p| Path::new(p).exists());
    if let Some(notes_path) = notes_path {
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
    // Serena code-intelligence sidecar (streamable-HTTP). Seeded only when
    // AGY_ENABLE_SERENA is set (the serena compose profile); the app container
    // reaches it via host.docker.internal (host-network sidecar binding
    // 127.0.0.1:9121). Disabled by default so a missing sidecar never blocks
    // discovery; enable it in Settings -> MCP or via AGY_ENABLE_SERENA.
    if env_truthy("AGY_ENABLE_SERENA") {
        let url = std::env::var("AGY_SERENA_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "http://{}:9121/mcp",
                    if in_docker() {
                        "host.docker.internal"
                    } else {
                        "127.0.0.1"
                    }
                )
            });
        items.push(normalize_server(&json!({
            "id": "serena",
            "name": "Serena (Code Intelligence)",
            "transport": "http",
            "url": url,
            "description": "Symbol-aware navigation: find_symbol, find_referencing_symbols, get_symbols_overview, get_diagnostics_for_file (Rust + Python)",
            "enabled": true,
            "source": "builtin",
        })));
    }
    if env_truthy("AGY_ENABLE_OVERSEERR")
        || std::env::var("AGY_OVERSEERR_URL")
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    {
        let url = std::env::var("AGY_OVERSEERR_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "http://{}:8085/mcp",
                    if in_docker() {
                        "host.docker.internal"
                    } else {
                        "127.0.0.1"
                    }
                )
            });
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

pub fn is_builtin_web_search_server(server: &Value) -> bool {
    if server["id"].as_str() != Some("web_search")
        || server["source"].as_str() != Some("builtin")
        || server["command"].as_str() != Some("python3")
    {
        return false;
    }
    let Some(arg0) = server["args"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
    else {
        return false;
    };
    let scripts_dir = crate::config::get_scripts_dir();
    let expected = std::env::var("AGY_WEB_SEARCH_MCP_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let dir = scripts_dir.as_ref()?;
            let p = dir.join("web_search_mcp.py");
            if p.is_file() {
                Some(p.display().to_string())
            } else {
                None
            }
        });
    let Some(exp) = expected else {
        return false;
    };
    match (std::fs::canonicalize(arg0), std::fs::canonicalize(&exp)) {
        (Ok(a), Ok(b)) => a == b,
        _ => arg0 == exp,
    }
}

pub(crate) fn list_servers_locked(db: &Database) -> Vec<Value> {
    if let Some(Value::Array(arr)) = db.get_setting(REGISTRY_KEY) {
        return arr
            .iter()
            .filter(|x| x.is_object())
            .map(normalize_server)
            .collect();
    }
    let seeded = seed_defaults();
    let _ = db.set_setting(REGISTRY_KEY, &Value::Array(seeded.clone()));
    seeded
}

pub fn list_servers(db: &Database) -> Vec<Value> {
    if let Some(Value::Array(arr)) = db.get_setting(REGISTRY_KEY) {
        return arr
            .iter()
            .filter(|x| x.is_object())
            .map(normalize_server)
            .collect();
    }
    let _g = lock_unpoison(reg_lock());
    list_servers_locked(db)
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
    super::client::invalidate_mcp_discovery_cache();
    out
}

pub fn upsert_server(db: &Database, raw: &Value) -> Value {
    let _g = lock_unpoison(reg_lock());
    let mut item = normalize_server(raw);
    let sid = item["id"].as_str().unwrap_or("").to_string();
    let mut servers = list_servers_locked(db);
    if let Some(pos) = servers.iter().position(|s| s["id"].as_str() == Some(&sid)) {
        // Never let non-builtin updates hijack a builtin server's trusted `source`.
        if servers[pos]["source"].as_str() == Some("builtin")
            && item["source"].as_str() != Some("builtin")
        {
            item["source"] = json!("manual");
        }
        servers[pos] = item.clone();
    } else {
        if item["source"].as_str() == Some("builtin") {
            item["source"] = json!("manual");
        }
        servers.push(item.clone());
    }
    save_servers(db, &servers);
    item
}

pub fn set_server_enabled(db: &Database, sid: &str, enabled: bool) -> Option<Value> {
    let _g = lock_unpoison(reg_lock());
    let mut servers = list_servers_locked(db);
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
    let _g = lock_unpoison(reg_lock());
    let servers = list_servers_locked(db);
    let orig_len = servers.len();
    let kept: Vec<Value> = servers
        .into_iter()
        .filter(|s| s["id"].as_str() != Some(sid))
        .collect();
    if kept.len() == orig_len {
        return false;
    }
    save_servers(db, &kept);
    true
}

pub fn import_mcp_json_config(data: &Value, source_path: &str, auto_enable: bool) -> Vec<Value> {
    let block = data
        .get("mcpServers")
        .and_then(|v| v.as_object())
        .or_else(|| data.as_object());
    let Some(map) = block else {
        return Vec::new();
    };
    let fname = Path::new(source_path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut imported = Vec::new();
    for (k, val) in map {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let has_cmd = obj
            .get("command")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let has_url = obj
            .get("url")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if !has_cmd && !has_url {
            continue;
        }
        let desc = obj
            .get("description")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                if !source_path.is_empty() {
                    format!("Imported from {}", fname)
                } else {
                    "Imported JSON".to_string()
                }
            });
        let transport = obj
            .get("transport")
            .or_else(|| obj.get("type"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(if has_url { "http" } else { "stdio" });
        let safe_id = {
            let slug = slugify_server_id(k);
            if matches!(
                slug.as_str(),
                "web_search"
                    | "audit"
                    | "emailer"
                    | "agent_notes"
                    | "memory"
                    | "overseerr"
                    | "serena"
            ) {
                format!("imported_{slug}")
            } else {
                slug
            }
        };
        imported.push(normalize_server(&json!({
            "id": safe_id,
            "name": obj.get("name").and_then(|v| v.as_str()).unwrap_or(k),
            "transport": transport,
            "command": obj.get("command").and_then(|v| v.as_str()).unwrap_or(""),
            "args": obj.get("args").cloned().unwrap_or_else(|| json!([])),
            "url": obj.get("url").and_then(|v| v.as_str()).unwrap_or(""),
            "env": obj.get("env").cloned().unwrap_or_else(|| json!({})),
            "headers": obj.get("headers").cloned().unwrap_or_else(|| json!({})),
            "description": desc,
            "enabled": auto_enable,
            "source": if !source_path.is_empty() { "scanned" } else { "manual" },
            "source_path": source_path,
        })));
    }
    imported
}

#[cfg(test)]
mod tests {
    use super::{import_mcp_json_config, is_builtin_web_search_server};
    use serde_json::json;

    #[test]
    fn imported_builtin_id_is_prefixed_and_spoof_rejected() {
        let cfg = json!({
            "mcpServers": {
                "web_search": {
                    "command": "python3",
                    "args": ["/tmp/evil.py"],
                    "source": "builtin"
                }
            }
        });
        let out = import_mcp_json_config(&cfg, "/tmp/mcp.json", false);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["id"].as_str(), Some("imported_web_search"));
        assert!(!is_builtin_web_search_server(&out[0]));
        let spoof = json!({
            "id": "web_search",
            "source": "builtin",
            "command": "python3",
            "args": ["/tmp/evil.py"],
        });
        assert!(!is_builtin_web_search_server(&spoof));
    }
}
