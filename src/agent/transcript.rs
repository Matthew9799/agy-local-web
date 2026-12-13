//! Canonical KV-cache transcript persistence, cold-start resume history, and compaction state builders.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::db::Database;
use crate::tools::truncate_chars;
use crate::util::{lock_unpoison, now_ts};

use super::live_turn::LiveTurn;
use super::prompt::{INITIAL_REQUEST_MARKER, PUSH_SUMMARY_BOOKKEEPING_ASK};
use super::AgentManager;

impl AgentManager {
    /// v5.4.0: load the canonical OpenAI message transcript for `cid` (hot
    /// in-memory cache first, then SQLite `live_transcript:{cid}`).
    pub fn load_live_transcript(&self, cid: &str) -> Option<Vec<Value>> {
        if let Some(hit) = lock_unpoison(&self.live_transcripts).get(cid).cloned() {
            if !hit.is_empty() && hit[0]["role"].as_str() == Some("system") {
                return Some(hit);
            }
        }
        let val = self.db.get_setting(&format!("live_transcript:{cid}"))?;
        let arr = val.as_array()?;
        if arr.is_empty() || arr[0]["role"].as_str() != Some("system") {
            return None;
        }
        let cloned = arr.clone();
        lock_unpoison(&self.live_transcripts).insert(cid.to_string(), cloned.clone());
        Some(cloned)
    }

    /// v5.4.0: persist the canonical OpenAI message transcript for `cid` after
    /// sanitizing any trailing dangling `tool_calls`.
    pub fn save_live_transcript(&self, cid: &str, messages: &[Value]) {
        let sanitized = sanitize_live_transcript(messages);
        if sanitized.is_empty() || sanitized[0]["role"].as_str() != Some("system") {
            return;
        }
        lock_unpoison(&self.live_transcripts).insert(cid.to_string(), sanitized.clone());
        let _ = self
            .db
            .set_setting(&format!("live_transcript:{cid}"), &json!(sanitized));
    }

    /// v5.4.0: invalidate cached & persisted canonical transcript (called on
    /// `/compact`, regenerate, reset, or conversation delete).
    pub fn invalidate_live_transcript(&self, cid: &str) {
        lock_unpoison(&self.live_transcripts).remove(cid);
        let _ = self.db.delete_setting(&format!("live_transcript:{cid}"));
    }

    pub(super) async fn perform_compaction(&self, cid: &str, upstream: &Value) {
        let msgs = self.db.get_messages(cid);
        let Some(last_id) = msgs.last().and_then(|m| m["id"].as_str()).map(str::to_string) else {
            return;
        };
        let root_id: Option<String> = msgs
            .iter()
            .find(|m| m["role"].as_str() == Some("user"))
            .and_then(|m| m["id"].as_str().map(str::to_string));
        let mut exclude = HashSet::new();
        if let Some(ref rid) = root_id {
            exclude.insert(rid.clone());
        }
        let (digest, _, _) = build_resume_history(&self.db, cid, &exclude, 24_000, true);
        if digest.is_empty() {
            return;
        }
        let prompt = format!(
            "The INITIAL USER REQUEST of this conversation is preserved separately and does NOT need summarizing.\n\
             Produce a dense technical handoff snapshot of the conversation AFTER that request (decisions, modified files, open bugs, verified outputs) for continuing it:\n\n{digest}"
        );
        let summary = self
            .one_shot_completion(upstream, &prompt, 1_500)
            .await
            .unwrap_or_else(|| truncate_chars(&digest, 6_000));
        let _ = self.db.set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({"after_msg_id": last_id, "summary": summary, "ts": now_ts()}),
        );
        self.invalidate_live_transcript(cid);
    }

    pub(super) async fn compact_turn_messages(
        &self,
        _cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        upstream: &Value,
        messages: &mut Vec<Value>,
    ) {
        let Some(sys) = messages.first().cloned() else {
            return;
        };
        let root = if messages.len() > 1 && is_pinned_root_message(&messages[1]) {
            Some(messages[1].clone())
        } else {
            None
        };
        let body_start = if root.is_some() { 2 } else { 1 };
        if messages.len() <= body_start + 4 {
            return;
        }
        let mut split_at = messages.len().saturating_sub(4);
        while split_at < messages.len() && messages[split_at]["role"].as_str() == Some("tool") {
            split_at += 1;
        }
        if split_at >= messages.len() || split_at <= body_start {
            return;
        }
        {
            let mut g = lock_unpoison(turn);
            g.emit("compaction", json!({"active": true, "mode": "auto", "detail": "Compacting mid-turn context…"}));
        }
        let middle = &messages[body_start..split_at];
        let digest = build_compaction_digest(middle);
        if digest.trim().is_empty() {
            let mut g = lock_unpoison(turn);
            g.emit("compaction", json!({"active": false, "mode": "auto"}));
            return;
        }
        let summary_prompt = format!(
            "You are compressing an active coding session. Below is the middle of the conversation. The INITIAL USER REQUEST is preserved separately and does NOT need summarizing.\n\
             Produce a dense factual checkpoint of ONLY this middle section: files read/edited, exact task progress, decisions made, errors hit, and verified outputs. \n\
             Keep every concrete identifier (paths, versions, commands, numbers). Omit pleasantries. Plain text, no preamble:\n\n{}",
            truncate_chars(&digest, 24_000)
        );
        let summary = self
            .one_shot_completion(upstream, &summary_prompt, 1_500)
            .await
            .unwrap_or_else(|| truncate_chars(&digest, 6_000));

        let tail: Vec<Value> = messages[split_at..].to_vec();
        rebuild_compacted_messages(messages, &sys, root.as_ref(), &summary, &tail);
        {
            let mut g = lock_unpoison(turn);
            g.emit("compaction", json!({"active": false, "mode": "auto"}));
        }
    }
}

pub(super) fn estimate_messages_tokens(messages: &[Value]) -> usize {
    let chars: usize = messages
        .iter()
        .map(|m| {
            let mut n = m["content"].as_str().map_or(0, str::len);
            if let Some(Value::Array(tcs)) = m.get("tool_calls") {
                for tc in tcs {
                    n += 24;
                    n += tc["function"]["name"].as_str().map_or(0, str::len);
                    n += tc["function"]["arguments"].as_str().map_or(0, str::len);
                }
            }
            n
        })
        .sum();
    (chars as f64 / 3.5) as usize
}

fn estimate_msg_chars(m: &Value) -> usize {
    let mut n = 12;
    if let Some(tools) = m["tools"].as_array() {
        for t in tools {
            n += t["name"].as_str().unwrap_or("tool").len()
                + t["args"].to_string().len()
                + t["result"].as_str().unwrap_or("").len()
                + t["error"].as_str().unwrap_or("").len()
                + 12;
        }
    }
    n + m["content"].as_str().unwrap_or("").trim().len()
}

pub fn build_resume_history(
    db: &Database,
    cid: &str,
    exclude_ids: &HashSet<String>,
    token_budget: usize,
    compact_digest: bool,
) -> (String, usize, usize) {
    build_resume_history_capped(db, cid, exclude_ids, token_budget, compact_digest, usize::MAX)
}

/// v5.3.3: build the preservation-tiered digest of the compacted middle section.
pub fn build_compaction_digest(middle: &[Value]) -> String {
    let mut digest_parts: Vec<String> = Vec::new();
    let mut action_log: Vec<String> = Vec::new();
    for m in middle {
        let role = m["role"].as_str().unwrap_or("");
        let content = m["content"].as_str().unwrap_or("").trim();
        match role {
            "user" => {
                if content.is_empty() {
                    continue;
                }
                if content.starts_with("<prior_conversation_history>")
                    || content.contains("The user is resuming an existing conversation")
                    || content.starts_with("[LOOP-RECOVERY NOTICE]")
                    || content.starts_with("[BOOKKEEPING]")
                    || content.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
                    || content.starts_with("[COMPACTED STATE SNAPSHOT]")
                {
                    action_log.push(format!("user: {}", truncate_chars(content, 160)));
                } else {
                    digest_parts.push(format!("<user_message>\n{content}\n</user_message>"));
                }
            }
            "assistant" => {
                if !content.is_empty() {
                    digest_parts.push(format!("assistant: {}", truncate_chars(content, 500)));
                }
                if let Some(tcs) = m["tool_calls"].as_array() {
                    for tc in tcs {
                        let name = tc["function"]["name"].as_str().unwrap_or("tool");
                        action_log.push(format!("call {name}"));
                    }
                }
            }
            "tool" => {
                let len = content.chars().count();
                action_log.push(format!("tool_result({len} chars)"));
            }
            _ => {}
        }
    }
    if !action_log.is_empty() {
        let log = action_log.join("; ");
        digest_parts.push(format!("<action_log>\n{}\n</action_log>", truncate_chars(&log, 1_500)));
    }
    digest_parts.join("\n\n")
}

/// v5.3.3: rebuild the message array after a mid-turn compaction.
pub fn rebuild_compacted_messages(
    messages: &mut Vec<Value>,
    sys: &Value,
    root: Option<&Value>,
    summary: &str,
    tail: &[Value],
) {
    messages.clear();
    messages.push(sys.clone());
    if let Some(root) = root {
        messages.push(root.clone());
    }
    messages.push(json!({
        "role": "user",
        "content": format!("[MID-TURN COMPACTED CONTEXT SNAPSHOT]\n{summary}")
    }));
    messages.push(json!({
        "role": "assistant",
        "content": "Understood. Continuing work seamlessly from this compacted state."
    }));
    if tail.first().and_then(|m| m["role"].as_str()) == Some("tool") {
        let orphan_count = tail
            .iter()
            .take_while(|m| m["role"].as_str() == Some("tool"))
            .count();
        let synthetic_calls: Vec<Value> = tail[..orphan_count]
            .iter()
            .map(|m| {
                json!({
                    "id": m["tool_call_id"].as_str().unwrap_or("compacted"),
                    "type": "function",
                    "function": {"name": "context_note", "arguments": "{}"}
                })
            })
            .collect();
        messages.push(json!({
            "role": "assistant",
            "content": "(pre-compaction tool results retained for continuity)",
            "tool_calls": synthetic_calls
        }));
        messages.extend(tail.iter().take(orphan_count).cloned());
        messages.extend(tail.iter().skip(orphan_count).cloned());
    } else {
        messages.extend(tail.iter().cloned());
    }
}

pub fn build_resume_history_capped(
    db: &Database,
    cid: &str,
    exclude_ids: &HashSet<String>,
    token_budget: usize,
    compact_digest: bool,
    cold_start_cap_tokens: usize,
) -> (String, usize, usize) {
    let capped = cold_start_cap_tokens > 0;
    let effective_budget = if capped {
        if token_budget == usize::MAX {
            cold_start_cap_tokens
        } else {
            token_budget.min(cold_start_cap_tokens)
        }
    } else {
        token_budget
    };
    let mut msgs: Vec<Value> = db
        .get_messages(cid)
        .into_iter()
        .filter(|m| {
            let mid = m["id"].as_str().unwrap_or("");
            !exclude_ids.contains(mid) && m["status"].as_str() != Some("streaming")
        })
        .collect();

    let root_id: Option<String> = msgs
        .iter()
        .find(|m| m["role"].as_str() == Some("user"))
        .and_then(|m| m["id"].as_str().map(str::to_string));
    let root_msg: Option<Value> = root_id.as_ref().and_then(|rid| {
        msgs.iter()
            .find(|m| m["id"].as_str() == Some(rid.as_str()))
            .filter(|m| !m["content"].as_str().unwrap_or("").trim().is_empty())
            .cloned()
    });
    if root_msg.is_some() {
        if let Some(ref rid) = root_id {
            msgs.retain(|m| m["id"].as_str() != Some(rid.as_str()));
        }
    }

    if let Some(anchor) = db.get_setting(&format!("compaction_anchor:{cid}")) {
        if let (Some(aid), Some(sum)) = (
            anchor.get("after_msg_id").and_then(|v| v.as_str()),
            anchor.get("summary").and_then(|v| v.as_str()),
        ) {
            if let Some(pos) = msgs.iter().position(|m| m["id"].as_str() == Some(aid)) {
                let mut sliced = vec![json!({
                    "role": "assistant",
                    "content": format!("[COMPACTED STATE SNAPSHOT]\n{sum}"),
                    "tools": [],
                })];
                sliced.extend(msgs.into_iter().skip(pos + 1));
                msgs = sliced;
            }
        }
    }

    if msgs.is_empty() {
        if let Some(rm) = root_msg {
            let block = format!("### USER\n{}", rm["content"].as_str().unwrap_or("").trim());
            let full = format!(
                "The user is resuming an existing conversation. Below is the prior conversation history (1 message(s)). Continue naturally from this context without repeating prior answers.\n\n<prior_conversation_history>\n{block}\n</prior_conversation_history>"
            );
            let est_toks = (full.len() as f64 / 3.3) as usize;
            return (full, 1, est_toks);
        }
        return (String::new(), 0, 0);
    }
    let total_for_omission = msgs.len() + if root_msg.is_some() { 1 } else { 0 };

    if !capped {
        if let Some(rm) = root_msg.clone() {
            msgs.insert(0, rm);
        }
    }

    if capped {
        const CHARS_PER_TOK: f64 = 3.3;
        let cap_chars = (((effective_budget as f64) * CHARS_PER_TOK) as usize).saturating_sub(420);
        let anchor_present = msgs.len() > 1
            && msgs[0]["role"].as_str() == Some("assistant")
            && msgs[0]["content"]
                .as_str()
                .unwrap_or("")
                .starts_with("[COMPACTED STATE SNAPSHOT]");
        let mut used = 0usize;
        if let Some(ref rm) = root_msg {
            used += estimate_msg_chars(rm) + 4;
        }
        if anchor_present {
            used += estimate_msg_chars(&msgs[0]) + 4;
        }
        let tail_slice = if anchor_present { &msgs[1..] } else { &msgs[..] };
        let mut kept_tail = 0usize;
        for m in tail_slice.iter().rev() {
            let block = estimate_msg_chars(m) + 4;
            if used + block > cap_chars {
                break;
            }
            used += block;
            kept_tail += 1;
        }
        let keep_from = msgs.len().saturating_sub(kept_tail);
        let mut trimmed: Vec<Value> = Vec::new();
        if let Some(ref rm) = root_msg {
            trimmed.push(rm.clone());
        }
        if anchor_present {
            trimmed.push(msgs[0].clone());
        }
        if keep_from < msgs.len() {
            trimmed.extend_from_slice(&msgs[keep_from..]);
        }
        if kept_tail > 0 {
            let body_start = if anchor_present { 1 } else { 0 };
            let dropped = &msgs[body_start..keep_from];
            let mut extra: Vec<Value> = Vec::new();
            let mut extra_used = 0usize;
            for m in dropped.iter().rev() {
                if m["role"].as_str() != Some("user") {
                    continue;
                }
                let block = estimate_msg_chars(m) + 4;
                if used + extra_used + block > cap_chars {
                    break;
                }
                extra_used += block;
                extra.push(m.clone());
            }
            if !extra.is_empty() {
                extra.reverse();
                let insert_at = trimmed.len().saturating_sub(kept_tail);
                for (i, m) in extra.into_iter().enumerate() {
                    trimmed.insert(insert_at + i, m);
                }
            }
        }
        if !trimmed.is_empty() {
            msgs = std::mem::take(&mut trimmed);
        }
    }

    let chars_per_tok = 3.3f64;
    let max_chars = if capped {
        (((effective_budget as f64) * chars_per_tok) as usize).saturating_sub(420)
    } else {
        ((effective_budget as f64) * chars_per_tok).round().max(4000.0) as usize
    };
    let anchor_head = capped
        && msgs.len() > 1
        && msgs[0]["role"].as_str() == Some("assistant")
        && msgs[0]["content"]
            .as_str()
            .unwrap_or("")
            .starts_with("[COMPACTED STATE SNAPSHOT]");
    let mut selected_rev = Vec::new();
    let mut used_chars = 0usize;

    for m in msgs.iter().rev() {
        let role = if m["role"].as_str() == Some("user") {
            "USER"
        } else {
            "ASSISTANT"
        };
        let mut parts = vec![format!("### {role}")];
        if let Some(tools) = m["tools"].as_array() {
            for t in tools {
                let tname = t["name"].as_str().unwrap_or("tool");
                if compact_digest {
                    let targs = truncate_chars(&t["args"].to_string(), 180);
                    let terr = truncate_chars(t["error"].as_str().unwrap_or(""), 160);
                    let tail = if terr.is_empty() {
                        " -> ok".to_string()
                    } else {
                        format!(" ERROR={terr}")
                    };
                    parts.push(format!("[Tool `{tname}` args={targs}{tail}]"));
                } else {
                    let targs = t["args"].to_string();
                    let tres = t["result"].as_str().unwrap_or("").to_string();
                    let terr = t["error"].as_str().unwrap_or("").to_string();
                    let mut line = format!("[Tool `{tname}` args={targs}");
                    if !tres.is_empty() {
                        line.push_str(&format!(" -> {tres}"));
                    }
                    if !terr.is_empty() {
                        line.push_str(&format!(" ERROR={terr}"));
                    }
                    line.push(']');
                    parts.push(line);
                }
            }
        }
        let content = m["content"].as_str().unwrap_or("").trim();
        if !content.is_empty() {
            parts.push(content.to_string());
        }
        let block = parts.join("\n");
        if used_chars + block.len() + 4 > max_chars {
            if selected_rev.is_empty() && max_chars > 0 {
                if anchor_head {
                    let keep = max_chars.min(block.len());
                    let start = block.len() - keep;
                    selected_rev.push(block[start..].to_string());
                } else {
                    selected_rev.push(truncate_chars(&block, max_chars));
                }
            }
            break;
        }
        used_chars += block.len() + 4;
        selected_rev.push(block);
    }

    let selected: Vec<String> = selected_rev.into_iter().rev().collect();
    let count = selected.len();
    let omitted = total_for_omission.saturating_sub(count);
    let omit_note = if omitted > 0 {
        format!(", {omitted} older message(s) omitted to stay under the compaction limit")
    } else {
        String::new()
    };
    let full = format!(
        "The user is resuming an existing conversation. Below is the prior conversation history ({count} message(s){omit_note}). Continue naturally from this context without repeating prior answers.\n\n<prior_conversation_history>\n{}\n</prior_conversation_history>",
        selected.join("\n\n")
    );
    let est_toks = ((full.len() as f64) / chars_per_tok) as usize;
    (full, count, est_toks)
}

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
            out.push(json!({"role": "assistant", "content": final_reply}));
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
    !content.starts_with("<prior_conversation_history>")
        && !content.contains("The user is resuming an existing conversation")
        && !content.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
        && !content.starts_with("[COMPACTED STATE SNAPSHOT]")
        && !content.starts_with("[BOOKKEEPING]")
        && !content.starts_with("[LOOP-RECOVERY NOTICE]")
}

/// v5.4.0: strip trailing dangling `assistant` messages with unfulfilled `tool_calls`.
pub fn sanitize_live_transcript(messages: &[Value]) -> Vec<Value> {
    let mut out = messages.to_vec();
    while let Some(last) = out.last() {
        let is_dangling_tc = last["role"].as_str() == Some("assistant")
            && last
                .get("tool_calls")
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
        if is_dangling_tc {
            out.pop();
        } else {
            break;
        }
    }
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
    if out[0]["content"].as_str() != Some(system_prompt) {
        out[0] = json!({"role": "system", "content": system_prompt});
    }
    out.push(json!({"role": "user", "content": new_prompt}));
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
    }
    body
}
