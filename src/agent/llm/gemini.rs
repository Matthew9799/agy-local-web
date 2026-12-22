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
            push_content(
                &mut contents,
                "user",
                vec![
                    json!({"functionResponse": {"name": name, "response": {"output": m["content"]}}}),
                ],
            );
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
                parts.push(json!({"functionCall": {"name": fname, "args": fargs}}));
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
