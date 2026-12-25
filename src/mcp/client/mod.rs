//! MCP client: stdio/HTTP transports, discovery, and tool invocation.
//! Split 1:1 into `stdio`, `http`, `discovery`, and `call` (v5.22.0).

pub mod call;
pub mod discovery;
pub mod http;
pub mod stdio;

pub use call::call_mcp_tool;
pub use discovery::{discover_enabled_mcp_tools, discover_enabled_mcp_tools_checked};
pub use http::{shutdown_http_mcp_pool, sweep_idle_http_mcp_sessions};
pub use stdio::{shutdown_stdio_mcp_pool, sweep_idle_stdio_mcp_sessions};

/// Sweep idle pooled stdio/HTTP MCP sessions (called periodically from main.rs).
pub async fn sweep_idle_mcp_clients() {
    sweep_idle_stdio_mcp_sessions().await;
    sweep_idle_http_mcp_sessions().await;
}

/// Gracefully shut down all pooled stdio/HTTP MCP sessions on server exit.
pub async fn shutdown_mcp_clients() {
    shutdown_stdio_mcp_pool().await;
    shutdown_http_mcp_pool().await;
}

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::util::lock_unpoison;

/// Active MCP tool handle used during an agent turn.
#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub exposed_name: String,
    pub remote_name: String,
    pub server: Value,
    pub openai_schema: Value,
    /// True when the MCP tool declares `annotations.readOnlyHint: true` or
    /// belongs to the conservative built-in read-only MCP allowlist.
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub(super) struct RawToolMeta {
    remote_name: String,
    description: String,
    params: Value,
    read_only: bool,
}

pub(super) fn is_known_read_only_mcp_tool(remote_name: &str) -> bool {
    matches!(
        remote_name.trim().to_ascii_lowercase().as_str(),
        "web_search"
            | "web_fetch"
            | "search_engines"
            | "search_history"
            | "find_symbol"
            | "find_referencing_symbols"
            | "get_symbols_overview"
            | "get_diagnostics_for_file"
            | "list_memories"
            | "read_memory"
            | "get_current_config"
            | "check_onboarding_performed"
            | "note_search"
            | "note_list"
            | "note_get"
            | "mailer_status"
            | "mailer_log"
            | "preview_email"
            | "search_nodes"
            | "open_nodes"
            | "read_graph"
    )
}

pub(super) const MCP_DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(300);
pub(super) const MCP_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(10);
pub(super) const MAX_MCP_MSG_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_MCP_DESC_CHARS: usize = 1024;
pub(super) const MAX_MCP_PARAMS_BYTES: usize = 32 * 1024;

pub(super) fn sanitize_mcp_tool_name(raw: &str) -> String {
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
pub(super) type PerServerCache = Mutex<HashMap<String, (Instant, bool, String, Vec<RawToolMeta>)>>;
pub(super) static MCP_DISCOVERY_CACHE: OnceLock<PerServerCache> = OnceLock::new();

pub(super) fn mcp_discovery_cache() -> &'static PerServerCache {
    MCP_DISCOVERY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_mcp_discovery_cache() {
    if let Some(c) = MCP_DISCOVERY_CACHE.get() {
        lock_unpoison(c).clear();
    }
}
pub(super) fn initialize_payload() -> Value {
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

pub(super) fn action_payload_with_id(id: i64, request_payload: Option<(&str, Value)>) -> Value {
    let (method, params) = match request_payload {
        Some((tname, targs)) => ("tools/call", json!({"name": tname, "arguments": targs})),
        None => ("tools/list", json!({})),
    };
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}
