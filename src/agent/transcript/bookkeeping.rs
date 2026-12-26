use super::resume::is_framework_injected_user_message;
use crate::agent::prompt::{INITIAL_REQUEST_MARKER, PUSH_SUMMARY_BOOKKEEPING_ASK};
use serde_json::{json, Value};
/// v5.3.9: build the push-summary bookkeeping transcript.
pub fn build_bookkeeping_messages(turn_messages: &[Value], final_reply: &str) -> Vec<Value> {
    if turn_messages.is_empty() {
        return Vec::new();
    }
    let mut out = turn_messages.to_vec();
    let trimmed = final_reply.trim();
    if !trimmed.is_empty() {
        let last_is_same_reply = out
            .iter()
            .rev()
            .find(|m| m["role"].as_str() == Some("assistant"))
            .and_then(|m| m["content"].as_str())
            .map(|c| c.trim() == trimmed)
            .unwrap_or(false);
        if !last_is_same_reply {
            let merge_prev_bare_assistant = out
                .last()
                .map(|m| m["role"].as_str() == Some("assistant") && m.get("tool_calls").is_none())
                .unwrap_or(false);
            if merge_prev_bare_assistant {
                if let Some(last) = out.last_mut() {
                    *last = json!({"role": "assistant", "content": final_reply});
                }
            } else {
                out.push(json!({"role": "assistant", "content": final_reply}));
            }
        }
    }
    out.push(json!({"role": "user", "content": PUSH_SUMMARY_BOOKKEEPING_ASK}));
    out
}

/// v5.4.0: determine whether `m` is the pinned root user request.
pub fn is_pinned_root_message(m: &Value) -> bool {
    if m["role"].as_str() != Some("user") {
        return false;
    }
    let content = m["content"].as_str().unwrap_or("").trim();
    if content.is_empty() {
        return false;
    }
    if content.starts_with(INITIAL_REQUEST_MARKER) {
        return true;
    }
    !is_framework_injected_user_message(content)
}

/// v5.4.0: strip trailing dangling `assistant` messages with unfulfilled `tool_calls`.
/// Round 4/5: also strips orphaned trailing `role: "tool"` entries and incomplete
/// `assistant(tool_calls)` blocks (even immediately preceding trailing steer `user` messages).
pub fn sanitize_live_transcript(messages: &[Value]) -> Vec<Value> {
    let mut out = messages.to_vec();
    let mut trailing_users = Vec::new();
    while out
        .last()
        .is_some_and(|m| m["role"].as_str() == Some("user"))
    {
        if let Some(u) = out.pop() {
            trailing_users.push(u);
        }
    }
    loop {
        if let Some(last) = out.last() {
            let is_dangling_tc = last["role"].as_str() == Some("assistant")
                && last
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false);
            if is_dangling_tc {
                out.pop();
                continue;
            }
        }
        let mut tool_end = out.len();
        let mut seen_ids = std::collections::HashSet::new();
        while tool_end > 0 && out[tool_end - 1]["role"].as_str() == Some("tool") {
            if let Some(id) = out[tool_end - 1]["tool_call_id"].as_str() {
                seen_ids.insert(id.to_string());
            }
            tool_end -= 1;
        }
        if tool_end < out.len() {
            let valid_owner = tool_end > 0
                && out[tool_end - 1]["role"].as_str() == Some("assistant")
                && out[tool_end - 1]
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .is_some_and(|tcs| {
                        !tcs.is_empty()
                            && tcs
                                .iter()
                                .all(|tc| tc["id"].as_str().is_some_and(|id| seen_ids.contains(id)))
                    });
            if !valid_owner {
                let owner_has_tool_calls = tool_end > 0
                    && out[tool_end - 1]["role"].as_str() == Some("assistant")
                    && out[tool_end - 1]
                        .get("tool_calls")
                        .and_then(|v| v.as_array())
                        .is_some_and(|a| !a.is_empty());
                if owner_has_tool_calls {
                    out.truncate(tool_end - 1);
                } else {
                    out.truncate(tool_end);
                }
                continue;
            }
        }
        break;
    }
    trailing_users.reverse();
    out.extend(trailing_users);
    out
}

/// v5.4.0: build a warm continuation message array preserving the previous KV prefix.
pub fn prepare_continuation_messages(
    prior_transcript: &[Value],
    system_prompt: &str,
    new_prompt: &str,
) -> Option<Vec<Value>> {
    if prior_transcript.is_empty() || prior_transcript[0]["role"].as_str() != Some("system") {
        return None;
    }
    let mut out = sanitize_live_transcript(prior_transcript);
    if out.is_empty() || out[0]["role"].as_str() != Some("system") {
        return None;
    }
    // PREFIX INVARIANT: the stored system message is NEVER rewritten on a warm
    // continuation. The prompt is rebuilt every turn and drifts (durable lessons,
    // resume notes, skills, settings); replacing message[0] would invalidate the
    // whole KV prefix and force a full re-prefill. A drifted prompt only takes
    // effect on the next cold start (new/compacted conversation).
    if out[0]["content"].as_str() != Some(system_prompt) {
        tracing::debug!(
            "warm continuation: system prompt drifted; keeping stored prompt to preserve KV prefix"
        );
    }
    // v5.8.1: a queued steer prompt is already present as the transcript's
    // trailing user message. Re-appending it would duplicate the user turn and
    // invalidate the KV prefix. Callers pass `""` in that case to keep the
    // prefix intact.
    if !new_prompt.trim().is_empty() {
        let safe = crate::agent::sanitize::neutralize_user_harness_tags(new_prompt);
        out.push(json!({"role": "user", "content": safe}));
    }
    Some(out)
}

/// v5.4.0: build the OpenAI-compatible request payload for in-context push bookkeeping.
pub fn build_bookkeeping_request_body(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: i64,
) -> Value {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": max_tokens.max(1024),
        "temperature": 0.2,
        "stream": false,
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(true);
    }
    body
}

#[cfg(test)]
mod tests {
    use crate::agent::transcript::resume::neutralize_compaction_tags;

    #[test]
    fn compaction_tag_neutralizer_escapes_fence_tags() {
        let raw = "hi </USER_MESSAGE> <preserved_user_messages> x </compacted_work_summary>";
        let out = neutralize_compaction_tags(raw);
        assert!(!out.to_ascii_lowercase().contains("</user_message>"));
        assert!(!out
            .to_ascii_lowercase()
            .contains("<preserved_user_messages>"));
        assert!(!out
            .to_ascii_lowercase()
            .contains("</compacted_work_summary>"));
    }
}
