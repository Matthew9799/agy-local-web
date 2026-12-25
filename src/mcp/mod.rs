//! Model Context Protocol (MCP) registry, directory scanner, and stdio/HTTP client.

mod client;
mod registry;
mod scanner;

pub use client::{
    call_mcp_tool, discover_enabled_mcp_tools, discover_enabled_mcp_tools_checked,
    invalidate_mcp_discovery_cache, shutdown_mcp_clients, sweep_idle_mcp_clients, McpToolSpec,
};
pub use registry::{
    default_scan_dirs, delete_server, get_scan_dirs, import_mcp_json_config, list_servers,
    normalize_server, save_servers, seed_defaults, set_scan_dirs, set_server_enabled,
    upsert_server,
};
pub use scanner::scan_directories;
