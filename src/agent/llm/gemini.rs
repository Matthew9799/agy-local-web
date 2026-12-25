//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::collections::HashMap;

use serde_json::{json, Value};

use super::super::sanitize::strip_thinking_blocks;

pub(in crate::agent) fn parse_gemini_candidate_text(v: &Value) -> Option<String> {
    let parts = v["candidates"][0]["content"]["parts"].as_array()?;
    let out: String = parts
        .iter()
        .filter(|p| !p.get("thought").and_then(|t| t.as_bool()).unwrap_or(false))
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = strip_thinking_blocks(&out);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

pub(in crate::agent) fn build_gemini_payload(messages: &[Value], tools: &[Value]) -> Value {
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut tc_names: HashMap<String, String> = HashMap::new();
    for m in messages {
        if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tcs {
                if let (Some(id), Some(name)) = (tc["id"].as_str(), tc["function"]["name"].as_str())
                {
                    if !id.is_empty() && !name.is_empty() {
                        tc_names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }
    let push_content = |contents: &mut Vec<Value>, gem_role: &str, mut new_parts: Vec<Value>| {
        if new_parts.is_empty() {
            return;
        }
        if let Some(last) = contents.last_mut() {
            if last["role"].as_str() == Some(gem_role) {
                if let Some(arr) = last.get_mut("parts").and_then(|v| v.as_array_mut()) {
                    arr.append(&mut new_parts);
                    return;
                }
            }
        }
        contents.push(json!({"role": gem_role, "parts": new_parts}));
    };
    for m in messages {
        let role = m["role"].as_str().unwrap_or("user");
        if role == "system" {
            if let Some(s) = m["content"].as_str() {
                system_parts.push(json!({"text": s}));
            }
            continue;
        }
        if role == "tool" {
            let cid = m["tool_call_id"].as_str().unwrap_or("");
            let name = tc_names
                .get(cid)
                .map(|s| s.as_str())
                .unwrap_or(if cid.is_empty() { "tool" } else { cid });
            let mut fr = json!({"name": name, "response": {"output": m["content"]}});
            if !cid.is_empty() && !cid.starts_with("call_gm_") {
                fr["id"] = json!(cid);
            }
            push_content(&mut contents, "user", vec![json!({"functionResponse": fr})]);
            continue;
        }
        let gem_role = if role == "assistant" { "model" } else { "user" };
        let mut parts = Vec::new();
        if let Some(s) = m["content"].as_str() {
            if !s.is_empty() {
                parts.push(json!({"text": s}));
            }
        }
        if let Some(tcs) = m["tool_calls"].as_array() {
            for tc in tcs {
                let fname = tc["function"]["name"].as_str().unwrap_or("tool");
                let fargs: Value =
                    serde_json::from_str(tc["function"]["arguments"].as_str().unwrap_or("{}"))
                        .unwrap_or_else(|_| json!({}));
                let mut fc = json!({"name": fname, "args": fargs});
                if let Some(id) = tc["id"]
                    .as_str()
                    .filter(|s| !s.is_empty() && !s.starts_with("call_gm_"))
                {
                    fc["id"] = json!(id);
                }
                let mut part = json!({"functionCall": fc});
                if let Some(sig) = tc
                    .get("thought_signature")
                    .or_else(|| tc.get("thoughtSignature"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    part["thoughtSignature"] = json!(sig);
                }
                parts.push(part);
            }
        }
        push_content(&mut contents, gem_role, parts);
    }

    let mut payload = json!({"contents": contents});
    if !system_parts.is_empty() {
        payload["systemInstruction"] = json!({"parts": system_parts});
    }
    if !tools.is_empty() {
        let decls: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t["function"]["name"],
                    "description": t["function"]["description"],
                    "parameters": t["function"]["parameters"],
                })
            })
            .collect();
        payload["tools"] = json!([{"functionDeclarations": decls}]);
    }
    payload
}

pub(in crate::agent) fn sanitize_gemini_model_id(model: &str) -> Result<String, String> {
    let m = model.trim();
    if m.is_empty()
        || m.contains("..")
        || !m
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!("Invalid Gemini model identifier: {m}"));
    }
    Ok(m.to_string())
}

#[cfg(test)]
mod tests {
    use super::build_gemini_payload;
    use serde_json::json;

    #[test]
    fn gemini_payload_roundtrips_thought_signature_and_call_id() {
        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "gem_call_42",
                    "type": "function",
                    "thought_signature": "sig_abc123",
                    "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "gem_call_42",
                "content": "ok"
            }),
        ];
        let payload = build_gemini_payload(&msgs, &[]);
        let model_part = &payload["contents"][1]["parts"][0];
        assert_eq!(model_part["thoughtSignature"], json!("sig_abc123"));
        assert_eq!(model_part["functionCall"]["id"], json!("gem_call_42"));
        let resp_part = &payload["contents"][2]["parts"][0];
        assert_eq!(resp_part["functionResponse"]["id"], json!("gem_call_42"));
        assert_eq!(resp_part["functionResponse"]["name"], json!("read_file"));
    }
}
