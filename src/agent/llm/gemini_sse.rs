//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::super::live_turn::LiveTurn;
use super::super::sanitize::StreamMetaParser;
use super::super::AgentManager;
use super::reasoning::StreamStepMetaCtx;
use super::sse::{format_inband_sse_error, MAX_TOOL_ARGS_BYTES};

#[allow(clippy::too_many_arguments)]
pub(in crate::agent) fn parse_gemini_sse_payload(
    mgr: &AgentManager,
    cid: &str,
    turn: &Arc<Mutex<LiveTurn>>,
    meta_ctx: &mut StreamStepMetaCtx,
    meta_parser: &mut StreamMetaParser,
    line: &str,
    text: &mut String,
    tool_calls: &mut Vec<Value>,
    prompt_tokens: &mut i64,
    completion_tokens: &mut i64,
    cache_n: &mut i64,
    finish_reason: &mut String,
    loop_reported: &mut bool,
) -> Result<bool, String> {
    if !line.starts_with("data:") {
        return Ok(false);
    }
    let payload = line[5..].trim();
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        tracing::warn!(cid = %cid, len = payload.len(), "dropping malformed Gemini SSE JSON chunk");
        return Ok(false);
    };
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Err(format_inband_sse_error("Gemini", err));
        }
    }
    if let Some(block_reason) = v["promptFeedback"]["blockReason"].as_str() {
        let br = block_reason.trim();
        if !br.is_empty() && !br.eq_ignore_ascii_case("BLOCK_REASON_UNSPECIFIED") {
            return Err(format!("Gemini prompt blocked: {br}"));
        }
    }
    if let Some(um) = v.get("usageMetadata") {
        *prompt_tokens = um["promptTokenCount"].as_i64().unwrap_or(*prompt_tokens);
        *completion_tokens = um["candidatesTokenCount"]
            .as_i64()
            .unwrap_or(*completion_tokens);
        *cache_n = um["cachedContentTokenCount"].as_i64().unwrap_or(*cache_n);
    }
    if let Some(fr) = v["candidates"][0]["finishReason"].as_str() {
        let fr_t = fr.trim();
        if fr_t.eq_ignore_ascii_case("STOP") {
            *finish_reason = "stop".to_string();
        } else if fr_t.eq_ignore_ascii_case("MAX_TOKENS") {
            *finish_reason = "length".to_string();
        } else if !fr_t.is_empty() && !fr_t.eq_ignore_ascii_case("FINISH_REASON_UNSPECIFIED") {
            return Err(format!("Gemini stopped with finishReason: {fr_t}"));
        }
    }
    if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
        for p in parts {
            let is_thought = p.get("thought").and_then(|x| x.as_bool()).unwrap_or(false);
            if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                if !t.is_empty() {
                    if is_thought {
                        mgr.push_thought_delta(cid, turn, t, loop_reported);
                    } else {
                        mgr.apply_stream_text_chunk(cid, turn, meta_ctx, meta_parser, t, text);
                    }
                }
            }
            if let Some(fc) = p.get("functionCall") {
                let fname = fc["name"].as_str().unwrap_or("tool");
                let fargs = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let args_str = fargs.to_string();
                if args_str.len() > MAX_TOOL_ARGS_BYTES {
                    return Err(format!(
                        "Gemini tool call `{fname}` arguments exceeded {} MiB limit",
                        MAX_TOOL_ARGS_BYTES / (1024 * 1024)
                    ));
                }
                let call_id = fc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "call_gm_{}",
                            &uuid::Uuid::new_v4().simple().to_string()[..10]
                        )
                    });
                let mut tc_obj = json!({
                    "id": call_id,
                    "type": "function",
                    "function": {"name": fname, "arguments": args_str},
                });
                if let Some(sig) = p
                    .get("thoughtSignature")
                    .or_else(|| p.get("thought_signature"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    tc_obj["thought_signature"] = json!(sig);
                }
                tool_calls.push(tc_obj);
            }
        }
    }
    Ok(false)
}
