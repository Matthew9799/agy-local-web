//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::super::live_turn::LiveTurn;
use super::super::sanitize::StreamMetaParser;
use super::super::AgentManager;
use super::reasoning::StreamStepMetaCtx;
use super::sse::{format_inband_sse_error, ThinkTagSplitter, MAX_TOOL_ARGS_BYTES};

#[allow(clippy::too_many_arguments)]
pub(in crate::agent) fn parse_openai_sse_payload(
    mgr: &AgentManager,
    cid: &str,
    turn: &Arc<Mutex<LiveTurn>>,
    meta_ctx: &mut StreamStepMetaCtx,
    meta_parser: &mut StreamMetaParser,
    think_splitter: &mut ThinkTagSplitter,
    line: &str,
    text: &mut String,
    prompt_tokens: &mut i64,
    completion_tokens: &mut i64,
    cache_n: &mut i64,
    predicted_per_second: &mut Option<f64>,
    finish_reason: &mut String,
    saw_done: &mut bool,
    loop_reported: &mut bool,
    tool_acc: &mut HashMap<usize, (String, String, String)>,
) -> Result<bool, String> {
    if !line.starts_with("data:") {
        return Ok(false);
    }
    let payload = line[5..].trim();
    if payload == "[DONE]" {
        *saw_done = true;
        return Ok(true);
    }
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        tracing::warn!(cid = %cid, len = payload.len(), "dropping malformed OpenAI SSE JSON chunk");
        return Ok(false);
    };
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Err(format_inband_sse_error("LLM", err));
        }
    }
    if let Some(usage) = v.get("usage") {
        *prompt_tokens = usage["prompt_tokens"].as_i64().unwrap_or(*prompt_tokens);
        *completion_tokens = usage["completion_tokens"]
            .as_i64()
            .unwrap_or(*completion_tokens);
        if let Some(cached) = usage["prompt_tokens_details"]["cached_tokens"].as_i64() {
            *cache_n = cached;
        }
    }
    if let Some(timings) = v.get("timings") {
        if let Some(cn) = timings["cache_n"].as_i64() {
            *cache_n = cn;
        }
        if let Some(pps) = timings["predicted_per_second"].as_f64() {
            *predicted_per_second = Some(pps);
        }
    }
    let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
        return Ok(false);
    };
    if let Some(fr) = choice.get("finish_reason").and_then(|x| x.as_str()) {
        if !fr.is_empty() {
            *finish_reason = fr.to_string();
        }
    }
    let delta = &choice["delta"];
    if let Some(rc) = delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .and_then(|x| x.as_str())
    {
        if !rc.is_empty() {
            mgr.push_thought_delta(cid, turn, rc, loop_reported);
            mgr.try_extract_thought_meta(cid, turn, meta_ctx, rc);
        }
    }
    if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
        if !c.is_empty() {
            let mut thought_buf = String::new();
            let capture_thought = meta_ctx.enabled && !meta_ctx.meta_from_llm;
            think_splitter.push(
                c,
                |t| {
                    mgr.push_thought_delta(cid, turn, t, loop_reported);
                    if capture_thought {
                        thought_buf.push_str(t);
                    }
                },
                |vis| mgr.apply_stream_text_chunk(cid, turn, meta_ctx, meta_parser, vis, text),
            );
            if !thought_buf.is_empty() {
                mgr.try_extract_thought_meta(cid, turn, meta_ctx, &thought_buf);
            }
        }
    }
    if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
        const MAX_TOOL_CALLS_PER_STEP: usize = 64;
        for tc in tcs {
            let idx = if let Some(i) = tc.get("index").and_then(|x| x.as_u64()) {
                i as usize
            } else if let Some(id) = tc
                .get("id")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                if let Some((&existing_idx, _)) = tool_acc.iter().find(|(_, (eid, _, _))| eid == id)
                {
                    existing_idx
                } else {
                    let mut next = tool_acc.len();
                    while tool_acc.contains_key(&next) {
                        next += 1;
                    }
                    next
                }
            } else if let Some(&last_idx) = tool_acc.keys().max() {
                // Continuation fragment omitting both index and id belongs to the last active call.
                last_idx
            } else {
                0
            };
            if !tool_acc.contains_key(&idx) && tool_acc.len() >= MAX_TOOL_CALLS_PER_STEP {
                return Err(format!(
                    "Tool call count exceeded maximum of {MAX_TOOL_CALLS_PER_STEP} per step"
                ));
            }
            let entry = tool_acc
                .entry(idx)
                .or_insert_with(|| (format!("call_{}", idx + 1), String::new(), String::new()));
            if let Some(id) = tc.get("id").and_then(|x| x.as_str()) {
                if !id.is_empty() {
                    entry.0 = id.to_string();
                }
            }
            if let Some(n) = tc["function"]["name"].as_str() {
                if !n.is_empty() && entry.1 != n {
                    entry.1.push_str(n);
                }
            }
            if let Some(a) = tc["function"]["arguments"].as_str() {
                if entry.2.len().saturating_add(a.len()) > MAX_TOOL_ARGS_BYTES {
                    return Err(format!(
                        "Tool call `{}` arguments exceeded {} MiB limit",
                        entry.1,
                        MAX_TOOL_ARGS_BYTES / (1024 * 1024)
                    ));
                }
                entry.2.push_str(a);
            }
        }
    }
    Ok(false)
}
