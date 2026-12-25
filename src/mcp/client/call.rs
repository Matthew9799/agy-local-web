//! MCP tool invocation. Returns raw tool output (prefixed with `Error: MCP: ...`
//! on transport/JSON-RPC/`isError` failures) so the runner detects errors cleanly,
//! applies `cap_llm_tool_output` (head+tail+diagnostics + spill-to-disk), and
//! applies a single nonce-aware spotlighting pass without double-wrapping.

use serde_json::Value;

use super::http::query_http_mcp;
use super::stdio::query_stdio_mcp;
use super::McpToolSpec;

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
    }
}
