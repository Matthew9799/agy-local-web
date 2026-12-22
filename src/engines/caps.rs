//! Reasoning-capability parsing and pure helpers shared by all engine probes.
//! Split from `engines.rs` (v5.19.0).

use serde_json::{json, Value};

use crate::strata::{parse_reasoning_levels_from_template, template_supports_thinking_toggle};

use super::REASONING_ORDER;

pub(super) fn empty_caps_value() -> Value {
    json!({
        "reasoning_levels": [],
        "default_reasoning_level": "",
        "native_reasoning_effort": false,
        "reasoning_effort_rejected": [],
        "supports_thinking_toggle": false,
        "capabilities": {},
    })
}

pub(super) fn sort_reasoning_levels(levels: &mut Vec<String>) {
    levels.sort_by_key(|x| {
        REASONING_ORDER
            .iter()
            .position(|&r| r == x.as_str())
            .unwrap_or(999)
    });
    levels.dedup();
}

pub(super) fn pick_default_level(levels: &[String], candidate: &str) -> String {
    let cand = candidate.trim().to_lowercase();
    if !cand.is_empty() && (levels.is_empty() || levels.iter().any(|x| x == &cand)) {
        return cand;
    }
    if levels.iter().any(|x| x == "medium") {
        "medium".to_string()
    } else if levels.iter().any(|x| x == "high") {
        "high".to_string()
    } else {
        levels.first().cloned().unwrap_or_default()
    }
}

/// Parse reasoning levels, rejected levels, thinking toggle, and native
/// model capabilities from a `llama-server` `/props` payload.
pub fn parse_reasoning_caps_from_props(props: &Value) -> Value {
    if !props.is_object() {
        return empty_caps_value();
    }
    let ctc = props.get("chat_template_caps").and_then(|v| v.as_object());
    let mut rejected: Vec<String> = ctc
        .and_then(|c| c.get("reasoning_effort_rejected"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    rejected.sort();
    rejected.dedup();

    let mut levels: Vec<String> = Vec::new();
    let mut default_hint = String::new();

    if let Some(arr) = ctc
        .and_then(|c| c.get("reasoning_effort_levels"))
        .and_then(|v| v.as_array())
    {
        for v in arr {
            if let Some(s) = v.as_str() {
                let low = s.trim().to_lowercase();
                if !low.is_empty() && !levels.contains(&low) {
                    levels.push(low);
                }
            }
        }
    }
    if levels.is_empty() {
        if let Some(arr) = props
            .get("reasoning_levels")
            .or_else(|| props.get("reasoning_efforts"))
            .and_then(|v| v.as_array())
        {
            for v in arr {
                if let Some(s) = v.as_str() {
                    let low = s.trim().to_lowercase();
                    if !low.is_empty() && !levels.contains(&low) {
                        levels.push(low);
                    }
                }
            }
            default_hint = props["default_reasoning_level"]
                .as_str()
                .unwrap_or("")
                .to_string();
        }
    }
    let tmpl = props["chat_template"].as_str().unwrap_or("");
    let tmpl_thinking_toggle = template_supports_thinking_toggle(tmpl);
    if levels.is_empty() {
        let (lvls, dl) = parse_reasoning_levels_from_template(tmpl);
        levels = lvls;
        if default_hint.is_empty() {
            default_hint = dl;
        }
    } else if default_hint.is_empty() {
        let (_, dl) = parse_reasoning_levels_from_template(tmpl);
        default_hint = dl;
    }

    if let Some(dgs_eff) = props["default_generation_settings"]["params"]["reasoning_effort"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        default_hint = dgs_eff.to_string();
    } else if let Some(top_def) = props["default_reasoning_level"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        default_hint = top_def.to_string();
    }

    levels.retain(|l| !rejected.contains(l));
    sort_reasoning_levels(&mut levels);
    let has_native_levels = !levels.is_empty();
    let supports_thinking_toggle = tmpl_thinking_toggle;
    let mut capabilities = serde_json::Map::new();
    let modalities = props.get("modalities").and_then(|v| v.as_object());
    if let Some(c) = ctc {
        if let Some(b) = c.get("supports_tools").and_then(|v| v.as_bool()) {
            capabilities.insert("tools".to_string(), json!(b));
        }
        if let Some(b) = c
            .get("supports_parallel_tool_calls")
            .and_then(|v| v.as_bool())
        {
            capabilities.insert("parallel_tool_calls".to_string(), json!(b));
        }
        if let Some(b) = c.get("supports_reasoning_effort").and_then(|v| v.as_bool()) {
            capabilities.insert("reasoning".to_string(), json!(b));
        } else if has_native_levels || supports_thinking_toggle {
            capabilities.insert("reasoning".to_string(), json!(true));
        }
        if let Some(b) = c
            .get("supports_preserve_reasoning")
            .and_then(|v| v.as_bool())
        {
            capabilities.insert("preserve_reasoning".to_string(), json!(b));
        }
        if let Some(b) = c.get("supports_system_role").and_then(|v| v.as_bool()) {
            capabilities.insert("system_role".to_string(), json!(b));
        }
        if let Some(b) = c.get("supports_typed_content").and_then(|v| v.as_bool()) {
            capabilities.insert("typed_content".to_string(), json!(b));
        }
    } else if has_native_levels || supports_thinking_toggle {
        capabilities.insert("reasoning".to_string(), json!(true));
    }
    if let Some(m) = modalities {
        for key in ["vision", "video", "audio"] {
            if let Some(b) = m.get(key).and_then(|v| v.as_bool()) {
                capabilities.insert(key.to_string(), json!(b));
            }
        }
    }
    if !has_native_levels && supports_thinking_toggle {
        levels = vec![
            "off".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ];
    }
    let default_lvl = pick_default_level(&levels, &default_hint);

    json!({
        "reasoning_levels": levels,
        "default_reasoning_level": default_lvl,
        "native_reasoning_effort": has_native_levels,
        "reasoning_effort_rejected": rejected,
        "supports_thinking_toggle": supports_thinking_toggle,
        "capabilities": Value::Object(capabilities),
    })
}

pub(super) fn heuristic_reasoning_caps_for_model(
    model: &str,
    allow_template_toggle: bool,
) -> Value {
    let low = model.to_ascii_lowercase();
    if ["gpt-5.1", "gpt-5.2", "gpt-5.3", "gpt-5.4"]
        .iter()
        .any(|tok| low.contains(tok))
    {
        return json!({
            "reasoning_levels": ["none", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    if low.contains("gpt-5") || low.contains("gemini-3") {
        return json!({
            "reasoning_levels": ["minimal", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    if low.contains("gemini-2.5") && low.contains("flash") {
        return json!({
            "reasoning_levels": ["off", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    if low.contains("gemini-2.5") && low.contains("pro") {
        return json!({
            "reasoning_levels": ["low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        });
    }
    let toggleable_local = [
        "qwen3",
        "glm-4.5",
        "glm-4.7",
        "glm-5",
        "deepseek-r1",
        "deepseek-reasoner",
    ]
    .iter()
    .any(|tok| low.contains(tok));
    let other_reasoning = [
        "o1",
        "o3",
        "o4",
        "qwq",
        "kimi-k2",
        "minimax-m",
        "gpt-oss",
        "gemma4",
        "gemma-4",
        "phi-4-reasoning",
        "magistral",
        "cogito",
        "claude-3-7",
        "claude-sonnet-4",
        "claude-opus-4",
    ]
    .iter()
    .any(|tok| low.contains(tok));
    if toggleable_local && allow_template_toggle {
        json!({
            "reasoning_levels": ["off", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": true,
            "capabilities": {"reasoning": true},
        })
    } else if toggleable_local || other_reasoning {
        json!({
            "reasoning_levels": ["low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": true,
            "reasoning_effort_rejected": [],
            "supports_thinking_toggle": false,
            "capabilities": {"reasoning": true},
        })
    } else {
        empty_caps_value()
    }
}

pub(super) fn urlencode_query_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for b in val.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
