//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};

use crate::db::Database;

pub fn get_gemini_api_key(db: &Database) -> String {
    if let Some(cfg) = db.get_setting("llm_connection") {
        if cfg["type"].as_str() == Some("gemini") {
            if let Some(k) = cfg["api_key"].as_str() {
                if !k.trim().is_empty() {
                    return k.trim().to_string();
                }
            }
        }
    }
    if let Some(v) = db
        .get_setting("gemini_api_key")
        .and_then(|v| v.as_str().map(str::to_string))
    {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    std::env::var("GEMINI_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub(in crate::agent) struct HelperLlmGuard<'a>(&'a AtomicUsize);

impl<'a> HelperLlmGuard<'a> {
    pub(in crate::agent) fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for HelperLlmGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct ReasoningRequestOpts {
    pub reasoning_effort: Option<String>,
    pub enable_thinking: Option<bool>,
}

pub fn resolve_reasoning_opts(conv_level: &str, caps: &Value) -> Option<ReasoningRequestOpts> {
    let level = conv_level.trim().to_ascii_lowercase();
    if level.is_empty() {
        return None;
    }
    let levels: Vec<String> = caps["reasoning_levels"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let rejected: Vec<String> = caps["reasoning_effort_rejected"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let supports_toggle = caps["supports_thinking_toggle"].as_bool() == Some(true);
    let native_effort = caps["native_reasoning_effort"].as_bool().unwrap_or(true);

    if !native_effort && supports_toggle {
        return Some(ReasoningRequestOpts {
            reasoning_effort: None,
            enable_thinking: Some(level != "off" && level != "none"),
        });
    }

    if !levels.is_empty() {
        if level == "off" || level == "none" {
            if levels.iter().any(|l| l == "none") && !rejected.iter().any(|r| r == "none") {
                return Some(ReasoningRequestOpts {
                    reasoning_effort: Some("none".to_string()),
                    enable_thinking: if supports_toggle { Some(false) } else { None },
                });
            }
            if levels.iter().any(|l| l == "off") && !rejected.iter().any(|r| r == "off") {
                return Some(ReasoningRequestOpts {
                    reasoning_effort: Some("off".to_string()),
                    enable_thinking: if supports_toggle { Some(false) } else { None },
                });
            }
            if supports_toggle {
                return Some(ReasoningRequestOpts {
                    reasoning_effort: None,
                    enable_thinking: Some(false),
                });
            }
            return None;
        }
        if levels.iter().any(|l| l == &level) && !rejected.iter().any(|r| r == &level) {
            return Some(ReasoningRequestOpts {
                reasoning_effort: Some(level),
                enable_thinking: if supports_toggle { Some(true) } else { None },
            });
        }
        return None;
    }
    if supports_toggle {
        return Some(ReasoningRequestOpts {
            reasoning_effort: None,
            enable_thinking: Some(level != "off" && level != "none"),
        });
    }
    None
}

pub fn apply_reasoning_opts(body: &mut Value, opts: &ReasoningRequestOpts) {
    if let Some(ref eff) = opts.reasoning_effort {
        body["reasoning_effort"] = json!(eff);
    }
    if let Some(et) = opts.enable_thinking {
        body["chat_template_kwargs"] = json!({"enable_thinking": et});
    }
}

pub(in crate::agent) fn build_gemini_thinking_config(
    model: &str,
    reasoning_level: &str,
) -> Option<Value> {
    let m = model.trim().to_ascii_lowercase();
    let lvl = reasoning_level.trim().to_ascii_lowercase();
    if lvl.is_empty() {
        return None;
    }
    if m.starts_with("gemini-3") {
        let level_str = match lvl.as_str() {
            "off" | "none" | "minimal" => "MINIMAL",
            "low" => "LOW",
            "high" | "xhigh" | "max" => "HIGH",
            _ => "MEDIUM",
        };
        return Some(json!({
            "thinkingLevel": level_str,
            "includeThoughts": level_str != "MINIMAL",
        }));
    }
    if m.starts_with("gemini-2.5") {
        let is_flash = m.contains("flash");
        let budget = match lvl.as_str() {
            "off" | "none" => {
                if is_flash {
                    0
                } else {
                    128
                }
            }
            "low" | "minimal" => 1024,
            "high" | "xhigh" | "max" => 24576,
            _ => 8192,
        };
        return Some(json!({
            "thinkingBudget": budget,
            "includeThoughts": budget > 0,
        }));
    }
    None
}

pub(in crate::agent) struct StepOutcome {
    pub text: String,
    pub tool_calls: Vec<Value>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_n: i64,
    pub predicted_per_second: Option<f64>,
    pub finish_reason: String,
}

pub(in crate::agent) struct StreamStepMetaCtx {
    pub enabled: bool,
    pub allow_ai_title: bool,
    pub meta_from_llm: bool,
    pub meta_summary: String,
    /// Rolling buffer of early reasoning deltas so `[[CHAT_META: ...]]` emitted
    /// inside `<think>`/`reasoning_content` still updates sidebar metadata live.
    pub thought_meta_buf: String,
    /// v5.10.12: visible-content loop already reported this step (mirrors the
    /// `loop_reported` flag used for thinking deltas).
    pub content_loop_reported: bool,
}
