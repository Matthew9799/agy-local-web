//! Warm-start message assembly for a conversation turn: the pure decision
//! between reusing the live KV transcript and rebuilding a cold-start message
//! list from SQLite history.
//! Extracted from runner.rs (v5.6.2 module split) — behavior identical, the
//! assembly is now a pure function that can be unit-tested against canned
//! DB rows.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::tools::format_plan_status;

use super::prompt::INITIAL_REQUEST_MARKER;

/// Result of planning a cold start: the assembled message list plus the
/// history-digest inputs the caller must build from its own DB handle.
pub(super) struct ColdStartPlan {
    /// The full message list for the request (system + pins + digest + prompt).
    pub messages: Vec<Value>,
    /// Message ids to exclude from the resume-history digest.
    pub exclude_ids: HashSet<String>,
    /// Token cap for the digest build (3/4 of the compaction limit).
    pub cold_start_cap: usize,
}

/// Decide the cold-start inputs and assemble the message list. `user_msg_id`
/// may be empty when the current turn's user row is not known yet.
///
/// - `all_db_msgs`: every message row for the conversation (chronological).
/// - `prompt`: the current user prompt (already persisted or about to be).
/// - `assistant_msg_id`: the streaming assistant row for THIS turn (excluded).
/// - `user_msg_id`: the user row for THIS turn when known (excluded).
/// - `plan_steps`: persisted task-card rows; a non-empty list re-anchors the
///   model on the authoritative plan after compaction/resume (v5.5.2).
pub(super) fn plan_cold_start(
    all_db_msgs: &[Value],
    prompt: &str,
    assistant_msg_id: &str,
    user_msg_id: &str,
    system_prompt: &str,
    compaction_limit: usize,
    plan_steps: &[Value],
) -> ColdStartPlan {
    let exclude_ids = cold_start_exclude_ids(all_db_msgs, assistant_msg_id, user_msg_id);
    let cold_start_cap = (compaction_limit / 4) * 3;
    let messages = build_cold_start_messages(
        all_db_msgs,
        prompt,
        assistant_msg_id,
        user_msg_id,
        system_prompt,
        (String::new(), 0),
        plan_steps,
    );
    ColdStartPlan {
        messages,
        exclude_ids,
        cold_start_cap,
    }
}

/// Pure cold-start message assembly. `history_ctx.0` is the pre-built resume
/// digest text (empty when there is nothing to inject); the caller supplies
/// it because building it requires a DB handle.
pub(super) fn build_cold_start_messages(
    all_db_msgs: &[Value],
    prompt: &str,
    assistant_msg_id: &str,
    user_msg_id: &str,
    system_prompt: &str,
    history_ctx: (String, usize),
    plan_steps: &[Value],
) -> Vec<Value> {
    let root_msg_id = all_db_msgs
        .iter()
        .find(|m| m["role"].as_str() == Some("user"))
        .and_then(|m| m["id"].as_str().map(str::to_string));
    let mut cold = vec![json!({"role": "system", "content": system_prompt})];
    let root_prompt_text = root_msg_id.as_ref().and_then(|rid| {
        all_db_msgs
            .iter()
            .find(|m| m["id"].as_str() == Some(rid.as_str()))
            .and_then(|m| m["content"].as_str().map(str::to_string))
            .filter(|c| !c.trim().is_empty())
    });
    let root_is_current = if !user_msg_id.is_empty() {
        root_msg_id.as_deref() == Some(user_msg_id)
    } else {
        root_prompt_text.as_deref() == Some(prompt)
    };
    if let Some(ref rt) = root_prompt_text {
        if !root_is_current {
            let safe_rt = super::sanitize::neutralize_user_harness_tags(rt);
            cold.push(json!({
                "role": "user",
                "content": format!("{INITIAL_REQUEST_MARKER}\n{safe_rt}\n</initial_user_request>")
            }));
        }
    }
    if !history_ctx.0.is_empty() {
        cold.push(json!({"role": "user", "content": history_ctx.0}));
        cold.push(json!({"role": "assistant", "content": "Understood. I have reviewed the prior conversation context and will continue from here."}));
    }
    // v5.5.2: server-side plan-recall backstop — re-anchor the model on the
    // authoritative task card immediately after a compaction/resume so work
    // does not resume out of order.
    if !plan_steps.is_empty() {
        cold.push(json!({
            "role": "user",
            "content": super::sanitize::format_harness_notice(&format!(
                "[PLAN RE-ANCHOR] Context was compacted/resumed. This is the authoritative persisted plan — work strictly in this row order and call `get_steps` if you need to confirm state:\n{}",
                format_plan_status(plan_steps)
            )),
        }));
    }
    let _ = (assistant_msg_id, user_msg_id);
    let safe_prompt = super::sanitize::neutralize_user_harness_tags(prompt);
    cold.push(json!({"role": "user", "content": safe_prompt}));
    cold
}

/// Which message ids must be excluded from the resume-history digest so the
/// current turn's rows are not double-counted (assistant row, user row, and
/// the conversation root).
pub(super) fn cold_start_exclude_ids(
    all_db_msgs: &[Value],
    assistant_msg_id: &str,
    user_msg_id: &str,
) -> HashSet<String> {
    let root_msg_id = all_db_msgs
        .iter()
        .find(|m| m["role"].as_str() == Some("user"))
        .and_then(|m| m["id"].as_str().map(str::to_string));
    let mut exclude_ids: HashSet<String> = HashSet::from([assistant_msg_id.to_string()]);
    if !user_msg_id.is_empty() {
        exclude_ids.insert(user_msg_id.to_string());
    }
    if let Some(rid) = root_msg_id {
        exclude_ids.insert(rid);
    }
    exclude_ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, role: &str, content: &str) -> Value {
        json!({"id": id, "role": role, "content": content})
    }

    #[test]
    fn cold_start_pins_root_request_when_root_is_not_current() {
        let msgs = vec![
            msg("m1", "user", "first request"),
            msg("m2", "assistant", "first reply"),
        ];
        let out = build_cold_start_messages(
            &msgs,
            "current prompt",
            "a1",
            "m3",
            "SYS",
            (String::new(), 0),
            &[],
        );
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[0]["content"], "SYS");
        assert!(out[1]["content"]
            .as_str()
            .unwrap()
            .contains("<initial_user_request>"));
        assert!(out[1]["content"]
            .as_str()
            .unwrap()
            .contains("first request"));
        // Last message is always the current prompt.
        assert_eq!(out.last().unwrap()["content"], "current prompt");
    }

    #[test]
    fn cold_start_omits_root_pin_when_root_is_current_turn() {
        let msgs = vec![msg("m1", "user", "hello there")];
        let out = build_cold_start_messages(
            &msgs,
            "hello there",
            "a1",
            "m1",
            "SYS",
            (String::new(), 0),
            &[],
        );
        // No pinned root: only system + current prompt.
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["content"], "hello there");
    }

    #[test]
    fn cold_start_includes_history_digest_and_plan_reanchor() {
        let msgs = vec![msg("m1", "user", "old ask")];
        let steps = vec![json!({"title": "Audit Core", "status": "in_progress"})];
        let out = build_cold_start_messages(
            &msgs,
            "new prompt",
            "a1",
            "m9",
            "SYS",
            ("...prior context digest...".to_string(), 10),
            &steps,
        );
        let contents: Vec<&str> = out.iter().filter_map(|m| m["content"].as_str()).collect();
        assert!(contents.iter().any(|c| c.contains("prior context digest")));
        assert!(contents.iter().any(|c| c.starts_with("Understood.")));
        assert!(contents.iter().any(|c| c.contains("[PLAN RE-ANCHOR]")));
        // The plan re-anchor is an internal context message (no `hidden` field
        // on the LLM wire payload).
        let anchor = out
            .iter()
            .find(|m| {
                m["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("[PLAN RE-ANCHOR]")
            })
            .unwrap();
        assert!(anchor.get("hidden").is_none());
    }

    #[test]
    fn cold_start_empty_root_content_is_not_pinned() {
        let msgs = vec![msg("m1", "user", "   ")];
        let out = build_cold_start_messages(
            &msgs,
            "fresh prompt",
            "a1",
            "m1",
            "SYS",
            (String::new(), 0),
            &[],
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn plan_cold_start_derives_cap_and_exclusions() {
        let msgs = vec![msg("root", "user", "r"), msg("cur", "user", "now")];
        let plan = plan_cold_start(&msgs, "now", "a1", "cur", "SYS", 100, &[]);
        // Cap is 3/4 of the compaction limit.
        assert_eq!(plan.cold_start_cap, 75);
        assert!(plan.exclude_ids.contains("root"));
        assert!(plan.exclude_ids.contains("cur"));
        assert!(plan.exclude_ids.contains("a1"));
        // Messages are still assembled (history digest empty at plan time).
        assert_eq!(plan.messages.first().unwrap()["content"], "SYS");
    }

    #[test]
    fn exclude_ids_cover_assistant_user_and_root() {
        let msgs = vec![
            msg("root", "user", "r"),
            msg("mid", "assistant", "a"),
            msg("cur_user", "user", "c"),
        ];
        let ex = cold_start_exclude_ids(&msgs, "cur_asst", "cur_user");
        assert!(ex.contains("cur_asst"));
        assert!(ex.contains("cur_user"));
        assert!(ex.contains("root"));
        assert!(!ex.contains("mid"));
    }

    #[test]
    fn exclude_ids_omits_empty_user_msg_id() {
        let msgs = vec![msg("root", "user", "r")];
        let ex = cold_start_exclude_ids(&msgs, "a1", "");
        assert!(!ex.contains(""));
        assert!(ex.contains("a1"));
        assert!(ex.contains("root"));
    }
}
