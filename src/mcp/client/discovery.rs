//! MCP server discovery and tool-spec building. Split 1:1 from `client.rs` (v5.22.0).

use std::collections::HashSet;
use std::time::Instant;

use serde_json::{json, Value};

use super::super::registry::list_servers;
use super::http::query_http_mcp;
use super::stdio::query_stdio_mcp;
use super::{
    is_known_read_only_mcp_tool, mcp_discovery_cache, sanitize_mcp_tool_name, McpToolSpec,
    RawToolMeta, MAX_MCP_DESC_CHARS, MAX_MCP_PARAMS_BYTES, MCP_DISCOVERY_CACHE_TTL,
    MCP_NEGATIVE_CACHE_TTL,
};
use crate::db::Database;
use crate::util::lock_unpoison;

pub(super) fn mcp_server_fingerprint(srv: &Value) -> String {
    json!({
        "id": srv["id"],
        "enabled": srv["enabled"],
        "transport": srv["transport"],
        "url": srv["url"],
        "command": srv["command"],
        "args": srv["args"],
        "env": srv["env"],
        "headers": srv["headers"],
    })
    .to_string()
}

pub(super) async fn probe_single_server(
    client: &reqwest::Client,
    srv: &Value,
) -> Option<Vec<RawToolMeta>> {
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
        let read_only = t
            .get("annotations")
            .and_then(|a| a.get("readOnlyHint").or_else(|| a.get("read_only_hint")))
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| is_known_read_only_mcp_tool(remote_name));
        out.push(RawToolMeta {
            remote_name: remote_name.to_string(),
            description,
            params,
            read_only,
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
    let serena_allow_writes = db
        .get_setting("serena_allow_writes")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    for (srv, metas_opt) in servers.into_iter().zip(per_server_raw) {
        let Some(metas) = metas_opt else {
            continue;
        };
        let sid = srv["id"].as_str().unwrap_or("mcp").to_string();
        let is_serena_srv = sid.to_ascii_lowercase().contains("serena")
            || srv["name"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("serena");
        for meta in metas {
            // `M15`/`[SCAR-10]`: filter Serena's sidecar shell/dashboard tools
            // unconditionally (so models use built-in host-aware `run_command`
            // instead of running inside the isolated Serena container) and
            // filter Serena file-editing tools deterministically in code unless
            // opted in via `serena_allow_writes=true`.
            if should_filter_serena_write_tool(
                is_serena_srv,
                serena_allow_writes,
                &meta.remote_name,
            ) {
                continue;
            }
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
                read_only: meta.read_only,
            });
        }
    }
    (specs, failed_enabled)
}

fn should_filter_serena_write_tool(
    is_serena_srv: bool,
    serena_allow_writes: bool,
    remote_name: &str,
) -> bool {
    if !is_serena_srv {
        return false;
    }
    let name = remote_name.trim().to_ascii_lowercase();
    if matches!(name.as_str(), "execute_shell_command" | "open_dashboard") {
        return true;
    }
    !serena_allow_writes
        && matches!(
            name.as_str(),
            "replace_symbol_body"
                | "insert_after_symbol"
                | "insert_before_symbol"
                | "replace_regex"
                | "replace_content"
                | "replace_in_files"
                | "create_text_file"
                | "rename_symbol"
                | "safe_delete_symbol"
        )
}

#[cfg(test)]
mod tests {
    use super::should_filter_serena_write_tool;

    #[test]
    fn serena_write_tools_filtered_unless_opted_in() {
        for tool in [
            "replace_symbol_body",
            "insert_after_symbol",
            "insert_before_symbol",
            "replace_regex",
            "replace_content",
            "replace_in_files",
            "create_text_file",
            "rename_symbol",
            "safe_delete_symbol",
        ] {
            assert!(should_filter_serena_write_tool(true, false, tool));
            assert!(!should_filter_serena_write_tool(true, true, tool));
            assert!(!should_filter_serena_write_tool(false, false, tool));
        }
        // Sidecar shell and dashboard tools must never be exposed on Serena,
        // even when `serena_allow_writes` is enabled.
        for tool in ["execute_shell_command", "open_dashboard"] {
            assert!(should_filter_serena_write_tool(true, false, tool));
            assert!(should_filter_serena_write_tool(true, true, tool));
            assert!(!should_filter_serena_write_tool(false, false, tool));
        }
        assert!(!should_filter_serena_write_tool(true, false, "find_symbol"));
        assert!(!should_filter_serena_write_tool(
            true,
            false,
            "get_diagnostics_for_file"
        ));
    }
}
