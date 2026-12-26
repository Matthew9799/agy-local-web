//! Capped resume-history builders and compacted-message rebuild. Split 1:1 from `resume.rs` (v5.23.0).

use std::collections::HashSet;

use serde_json::{json, Value};

use super::preserved::{
    is_framework_injected_user_message, neutralize_compaction_tags, unwrap_initial_request,
};
use crate::db::Database;
use crate::tools::truncate_chars;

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

/// v5.5.8: tool-result bodies larger than this are omitted from the cold-resume
/// digest (the canonical transcript itself is never rewritten — this only
/// shapes the fresh context built on a cold start, so there is no KV-prefix
/// concern). Cleared placeholders stay verbatim so the record that a call
/// happened survives.
const COLD_RESUME_RESULT_MAX_CHARS: usize = 600;

pub fn build_resume_history(
    db: &Database,
    cid: &str,
    exclude_ids: &HashSet<String>,
    token_budget: usize,
    compact_digest: bool,
) -> (String, usize, usize) {
    build_resume_history_capped(
        db,
        cid,
        exclude_ids,
        token_budget,
        compact_digest,
        usize::MAX,
    )
}

pub fn format_compacted_snapshot_body(
    header: &str,
    preserved_users: &[String],
    summary: &str,
) -> String {
    let anchor = crate::agent::prompt::COMPACTION_ANCHOR_NOTE;
    if preserved_users.is_empty() {
        return format!("{header}\n{anchor}\n\n{summary}");
    }
    let user_blocks: String = preserved_users
        .iter()
        .enumerate()
        .map(|(i, u)| {
            format!(
                "<user_message order=\"{}\">\n{}\n</user_message>",
                i + 1,
                neutralize_compaction_tags(u)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let safe_summary = neutralize_compaction_tags(summary);
    if safe_summary.trim().is_empty() {
        format!(
            "{header}\n{anchor}\n<preserved_user_messages>\nChronological user messages (later order supersedes earlier preferences):\n{user_blocks}\n</preserved_user_messages>"
        )
    } else {
        format!(
            "{header}\n{anchor}\n<preserved_user_messages>\nChronological user messages (later order supersedes earlier preferences):\n{user_blocks}\n</preserved_user_messages>\n\n<compacted_work_summary>\n{safe_summary}\n</compacted_work_summary>"
        )
    }
}

/// v5.3.3: rebuild the message array after a mid-turn compaction (no extra
/// preserved user messages).
pub fn rebuild_compacted_messages(
    messages: &mut Vec<Value>,
    sys: &Value,
    root: Option<&Value>,
    summary: &str,
    tail: &[Value],
) {
    rebuild_compacted_messages_with_users(messages, sys, root, &[], summary, tail);
}

/// v5.4.3: rebuild the message array after a mid-turn compaction, preserving
/// `[system, pinned_root, snapshot(preserved_user_messages + work_summary), ack, tail]`
/// so the initial system prompt, initial user request, and all later user
/// messages survive verbatim while intermediate work during messages is compacted.
pub fn rebuild_compacted_messages_with_users(
    messages: &mut Vec<Value>,
    sys: &Value,
    root: Option<&Value>,
    preserved_users: &[String],
    summary: &str,
    tail: &[Value],
) {
    let root_raw = root
        .and_then(|r| r["content"].as_str())
        .map(unwrap_initial_request)
        .unwrap_or("");
    let filtered_users: Vec<String> = preserved_users
        .iter()
        .map(|u| u.trim())
        .filter(|u| !u.is_empty() && *u != root_raw)
        .map(str::to_string)
        .collect();
    let snapshot_content = format_compacted_snapshot_body(
        "[MID-TURN COMPACTED CONTEXT SNAPSHOT]",
        &filtered_users,
        summary,
    );

    messages.clear();
    messages.push(sys.clone());
    if let Some(root) = root {
        messages.push(root.clone());
    }
    messages.push(json!({
        "role": "user",
        "content": snapshot_content,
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
                let mut preserved: Vec<String> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                if let Some(arr) = anchor
                    .get("preserved_user_messages")
                    .and_then(|v| v.as_array())
                {
                    for u in arr.iter().filter_map(|v| v.as_str()) {
                        let t = u.trim();
                        if !t.is_empty() && seen.insert(t.to_string()) {
                            preserved.push(t.to_string());
                        }
                    }
                } else {
                    // Backfill verbatim user messages from the compacted prefix
                    // for anchors created before preserved_user_messages existed.
                    for m in &msgs[..=pos] {
                        if m["role"].as_str() != Some("user") {
                            continue;
                        }
                        let c = m["content"].as_str().unwrap_or("").trim();
                        if !is_framework_injected_user_message(c) && seen.insert(c.to_string()) {
                            preserved.push(c.to_string());
                        }
                    }
                }
                let snapshot_text =
                    format_compacted_snapshot_body("[COMPACTED STATE SNAPSHOT]", &preserved, sum);
                let mut sliced = vec![json!({
                    "role": "assistant",
                    "content": snapshot_text,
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
        let anchor_present = !msgs.is_empty()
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
        let tail_slice = if anchor_present {
            &msgs[1..]
        } else {
            &msgs[..]
        };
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
        ((effective_budget as f64) * chars_per_tok)
            .round()
            .max(4000.0) as usize
    };
    let anchor_head = capped
        && msgs.iter().take(2).any(|m| {
            m["role"].as_str() == Some("assistant")
                && m["content"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("[COMPACTED STATE SNAPSHOT]")
        });
    let format_msg_block = |m: &Value| -> String {
        let role = if m["role"].as_str() == Some("user") {
            "USER"
        } else if m["role"].as_str() == Some("tool") {
            "TOOL RESULT"
        } else {
            "ASSISTANT"
        };
        let mut parts = vec![format!("### {role}")];
        if m["role"].as_str() == Some("tool") {
            // v5.5.8 cold-resume clearing: stale (already cleared) results stay
            // verbatim placeholders; anything big that survived turn-end clearing
            // is summarized here so the resume digest cannot re-bloat the fresh
            // cold-start context. The transcript itself is never rewritten.
            let content = m["content"].as_str().unwrap_or("").trim();
            if content.starts_with("[cleared stale ") {
                parts.push(content.to_string());
            } else {
                let name = m["tool_name"]
                    .as_str()
                    .or_else(|| m["name"].as_str())
                    .unwrap_or("tool");
                let chars = content.chars().count();
                if chars > COLD_RESUME_RESULT_MAX_CHARS {
                    parts.push(format!(
                        "[omitted {chars}-char {name} result from cold-resume digest]"
                    ));
                } else {
                    parts.push(format!("[{name}] {content}"));
                }
            }
            return parts.join("\n");
        }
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
        parts.join("\n")
    };

    let pin_count = if capped {
        let mut n = 0usize;
        if root_msg.is_some() && !msgs.is_empty() {
            n += 1;
        }
        if msgs
            .get(n)
            .map(|m| {
                m["role"].as_str() == Some("assistant")
                    && m["content"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("[COMPACTED STATE SNAPSHOT]")
            })
            .unwrap_or(false)
        {
            n += 1;
        }
        n
    } else {
        0
    };

    let mut pinned_blocks: Vec<String> = Vec::new();
    let mut used_chars = 0usize;
    for m in &msgs[..pin_count] {
        let block = format_msg_block(m);
        if used_chars + block.len() + 4 <= max_chars {
            used_chars += block.len() + 4;
            pinned_blocks.push(block);
        } else if pinned_blocks.is_empty() && max_chars > 0 {
            let is_snap = m["content"]
                .as_str()
                .unwrap_or("")
                .starts_with("[COMPACTED STATE SNAPSHOT]");
            let clipped = if is_snap {
                let mut start = block.len().saturating_sub(max_chars);
                while start < block.len() && !block.is_char_boundary(start) {
                    start += 1;
                }
                block[start..].to_string()
            } else {
                truncate_chars(&block, max_chars)
            };
            used_chars += clipped.len() + 4;
            pinned_blocks.push(clipped);
        }
    }

    let mut selected_rev = Vec::new();
    for m in msgs[pin_count..].iter().rev() {
        let block = format_msg_block(m);
        if used_chars + block.len() + 4 > max_chars {
            if pinned_blocks.is_empty() && selected_rev.is_empty() && max_chars > 0 {
                if anchor_head {
                    let keep = max_chars.min(block.len());
                    let mut start = block.len().saturating_sub(keep);
                    while start < block.len() && !block.is_char_boundary(start) {
                        start += 1;
                    }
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

    let mut selected = pinned_blocks;
    selected.extend(selected_rev.into_iter().rev());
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
