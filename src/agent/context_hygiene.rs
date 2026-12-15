//! Context-hygiene passes applied to the canonical KV transcript at TURN BOUNDARIES.
//!
//! Prefix-impact rationale (the invariant this file must never break):
//! - The engine caches by exact token prefix. Any in-place edit of a historical
//!   message invalidates the KV slot from that message onward, costing a full
//!   re-prefill on the next turn.
//! - Therefore tool-result clearing here is deliberately NOT performed mid-stream:
//!   it rewrites already-sent bytes and guarantees eviction on the very next
//!   completion request.
//! - Instead, stale tool results are shrunk ONCE at turn end, right before
//!   `save_live_transcript`. The persisted transcript then becomes the new canonical
//!   prefix, so the next turn starts from a smaller context with ZERO extra
//!   eviction: the cost is one (unavoidable, because a new user message must be
//!   appended anyway) re-prefill of the shrunk transcript, which is strictly cheaper
//!   than re-prefilling the unshrunk one.
//! - Everything is append-only within a turn, preserving Manus-style KV hit rates
//!   during multi-step tool loops.

use serde_json::{json, Value};

use crate::tools::truncate_chars;
use crate::util::now_ts;

use super::transcript::is_framework_injected_user_message;
use super::AgentManager;

/// Tool results at or below this char count are left untouched: the placeholder
/// would not pay for itself and every rewrite is future complexity.
pub const CLEAR_MIN_CHARS: usize = 600;
/// Never clear tool results from the most recent N tool messages (the tail is
/// almost always still load-bearing for the next turn).
pub const CLEAR_KEEP_RECENT: usize = 8;

fn tool_content_len(m: &Value) -> usize {
    m["content"]
        .as_str()
        .map(str::chars)
        .map(|it| it.count())
        .unwrap_or(0)
}

fn tool_name_for(db: &AgentManager, cid: &str, m: &Value) -> String {
    // Resolve the friendly tool name from the last persisted assistant message's
    // tool_calls so the placeholder is self-describing ("[cleared search_directory
    // result — 8.2k chars; re-call the tool if needed]").
    let tc_id = m["tool_call_id"].as_str().unwrap_or("");
    let msgs = db.db.get_messages(cid);
    for am in msgs.iter().rev() {
        if am["role"].as_str() != Some("assistant") {
            continue;
        }
        if let Some(tcs) = am["tool_calls"].as_array() {
            for tc in tcs {
                if tc["id"].as_str().unwrap_or("") == tc_id {
                    return tc["function"]["name"]
                        .as_str()
                        .unwrap_or("tool")
                        .to_string();
                }
            }
        }
    }
    "tool".to_string()
}

/// v5.5.8: shrink stale, re-fetchable tool results in the canonical transcript.
/// Pure function over the message array so it is unit-testable in isolation.
/// Returns the shrunk array (never mutates in place) and how many results were
/// cleared. Rules:
/// - only `role: "tool"` messages with content >= CLEAR_MIN_CHARS
/// - never the last CLEAR_KEEP_RECENT tool messages
/// - the assistant message's `tool_calls` array is untouched (request/response
///   contract), so clearing only changes future request bodies, not history
///   semantics for the engine — and it happens at a turn boundary (see module docs).
pub fn clear_stale_tool_results(
    mgr: &AgentManager,
    cid: &str,
    messages: &[Value],
) -> Vec<Value> {
    let mut tool_positions: Vec<usize> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        if m["role"].as_str() == Some("tool") {
            tool_positions.push(i);
        }
    }
    if tool_positions.len() <= CLEAR_KEEP_RECENT {
        return messages.to_vec();
    }
    let clear_cutoff = tool_positions.len() - CLEAR_KEEP_RECENT;

    let mut out = messages.to_vec();
    let mut cleared = 0usize;
    for (rank, &i) in tool_positions.iter().enumerate() {
        // Clear only the OLDER results; the most recent CLEAR_KEEP_RECENT
        // (rank >= clear_cutoff) are load-bearing for the next turn.
        if rank >= clear_cutoff {
            continue;
        }
        let len = tool_content_len(&out[i]);
        if len < CLEAR_MIN_CHARS {
            continue;
        }
        let name = tool_name_for(mgr, cid, &out[i]);
        let kb = len as f64 / 1024.0;
        out[i]["content"] = json!(format!(
            "[cleared stale {name} result ({len} chars / {:.1}k) — re-call the tool if the content is needed again]",
            kb
        ));
        cleared += 1;
    }
    if cleared > 0 {
        tracing::info!(
            "context hygiene: cleared {cleared} stale tool results for conversation {cid}"
        );
    }
    out
}

impl AgentManager {
    /// Turn-end hook: clear stale tool results, then persist the canonical
    /// transcript. Callers must pass the FINAL message array of the turn.
    /// Prefix-safe by construction — see module docs.
    pub fn save_live_transcript_hygiene(&self, cid: &str, messages: &[Value]) {
        let shrunk = clear_stale_tool_results(self, cid, messages);
        self.save_live_transcript(cid, &shrunk);
    }
}

/// v5.5.8: post-turn reflection marker. The runner spawns a best-effort one-shot
/// LLM call that decides whether the finished turn produced a durable lesson worth
/// storing in the conversation's notes. Disabled by setting
/// `agent.reflection_enabled` to false (default: enabled for top-level turns only).
pub fn reflection_enabled(db: &AgentManager) -> bool {
    // Settings are cached cheaply enough for a once-per-turn read; a missing key
    // defaults to enabled per the design decision documented in ADR note.
    db.db
        .get_setting("agent_reflection_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Build the one-shot reflection request transcript. Deliberately NOT part of the
/// canonical KV prefix (it is a separate short request), so it cannot affect
/// conversation KV state at all.
pub fn build_reflection_prompt(turn_summary: &str) -> String {
    format!(
        "You are the memory curator for a coding agent. Review the end-of-turn summary below.\n\
         Reply with EXACTLY one line starting with SAVE: followed by a single durable lesson, \
         convention, or gotcha worth remembering across future sessions (max 240 chars). \
         Reply with SKIP: if nothing durable happened (routine work, no new knowledge).\n\n\
         TURN SUMMARY:\n{}",
        truncate_chars(turn_summary, 4_000)
    )
}

/// Parse the one-shot reply. Returns Some(lesson) only for a well-formed SAVE:
/// line; anything else (SKIP, junk, refusal, empty) is None. Fail-closed:
/// unparseable output stores nothing rather than guessing.
pub fn parse_reflection_reply(reply: &str) -> Option<String> {
    let trimmed = reply.trim();
    let line = trimmed.lines().find(|l| {
        l.trim().to_ascii_uppercase().starts_with("SAVE:")
    })?;
    let lesson = line.trim()["SAVE:".len()..].trim().to_string();
    if lesson.is_empty() || lesson.len() > 400 {
        return None;
    }
    Some(lesson)
}

/// Store a reflection lesson via the same durable notes mechanism the app uses
/// for its own plan/state persistence, so no new table or MCP dependency is needed.
pub fn store_reflection_note(db: &AgentManager, cid: &str, lesson: &str) {
    let key = format!("reflection_note:{cid}");
    if let Some(existing) = db.db.get_setting(&key) {
        if existing.as_str().map(|s| s == lesson).unwrap_or(false) {
            return; // idempotent: same lesson twice stores once
        }
    }
    let _ = db
        .db
        .set_setting(&key, &json!({"lesson": lesson, "ts": now_ts()}));
    tracing::info!("stored post-turn reflection note for conversation {cid}");
}

/// True when a message was authored by the human (used to gate reflection quality).
pub fn is_human_user_message(m: &Value) -> bool {
    m["role"].as_str() == Some("user") && !is_framework_injected_user_message(
        m["content"].as_str().unwrap_or(""),
    )
}
