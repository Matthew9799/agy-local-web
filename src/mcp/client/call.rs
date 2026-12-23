//! MCP tool invocation and output defanging. Split 1:1 from `client.rs` (v5.22.0).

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
