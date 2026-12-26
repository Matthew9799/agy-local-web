//! Canonical KV-cache transcript persistence, cold-start resume history, and compaction state builders.
use super::bookkeeping::{is_pinned_root_message, sanitize_live_transcript};
use super::resume::{
    build_compaction_digest, build_resume_history, extract_preserved_user_messages,
    is_framework_injected_user_message, rebuild_compacted_messages_with_users,
};

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::super::live_turn::LiveTurn;
use super::super::AgentManager;
use crate::tools::truncate_chars;
use crate::util::{lock_unpoison, now_ts};

impl AgentManager {
    fn insert_live_transcript(&self, cid: &str, messages: Vec<Value>) {
        let mut lts = lock_unpoison(&self.live_transcripts);
        if lts.len() >= super::super::runner::MAX_LIVE_TRANSCRIPTS && !lts.contains_key(cid) {
            let active: HashSet<String> = lock_unpoison(&self.turns).keys().cloned().collect();
            lts.retain(|k, _| active.contains(k));
            if lts.len() >= super::super::runner::MAX_LIVE_TRANSCRIPTS {
                let drop_n = lts.len() - super::super::runner::MAX_LIVE_TRANSCRIPTS + 1;
                let drop_keys: Vec<String> = lts.keys().take(drop_n).cloned().collect();
                for k in drop_keys {
                    lts.remove(&k);
                }
            }
        }
        lts.insert(cid.to_string(), messages);
    }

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
        self.insert_live_transcript(cid, cloned.clone());
        Some(cloned)
    }

    /// v5.4.0: persist the canonical OpenAI message transcript for `cid` after
    /// sanitizing any trailing dangling `tool_calls`.
    pub fn save_live_transcript(&self, cid: &str, messages: &[Value]) {
        let sanitized = sanitize_live_transcript(messages);
        if sanitized.is_empty() || sanitized[0]["role"].as_str() != Some("system") {
            return;
        }
        self.insert_live_transcript(cid, sanitized.clone());
        let _ = self
            .db
            .set_setting(&format!("live_transcript:{cid}"), &json!(sanitized));
    }

    /// v5.4.0: invalidate cached & persisted canonical transcript (called on
    /// `/compact`, regenerate, reset, or conversation delete).
    pub fn invalidate_live_transcript(&self, cid: &str) {
        let had_mem = lock_unpoison(&self.live_transcripts).remove(cid).is_some();
        let _ = self.db.delete_setting(&format!("live_transcript:{cid}"));
        // v5.8.0: one-time cleanup of the removed lazy-loading bookkeeping key.
        // Kept so upgrading clears stale rows left by v5.5.8..v5.7.1.
        let _ = self.db.delete_setting(&format!("deferred_tools:{cid}"));
        super::super::kv_diag::clear_conv(cid);
        crate::llama_slots::record_slot_event(
            "invalidate_live_transcript",
            format!("cid={cid} had_mem={had_mem}"),
        );
        tracing::warn!(
            cid = %cid,
            had_mem,
            "kv_diag: invalidate_live_transcript called"
        );
    }

    pub(in crate::agent) async fn perform_compaction(&self, cid: &str, upstream: &Value) {
        let msgs: Vec<Value> = self
            .db
            .get_messages(cid)
            .into_iter()
            .filter(|m| m["status"].as_str() != Some("streaming"))
            .collect();
        let Some(last_id) = msgs
            .last()
            .and_then(|m| m["id"].as_str())
            .map(str::to_string)
        else {
            return;
        };
        let root_id: Option<String> = msgs
            .iter()
            .find(|m| {
                m["role"].as_str() == Some("user")
                    && !m["hidden"]
                        .as_bool()
                        .or_else(|| m["hidden"].as_i64().map(|n| n != 0))
                        .unwrap_or(false)
            })
            .or_else(|| msgs.iter().find(|m| m["role"].as_str() == Some("user")))
            .and_then(|m| m["id"].as_str().map(str::to_string));
        let mut exclude = HashSet::new();
        if let Some(ref rid) = root_id {
            exclude.insert(rid.clone());
        }

        // Preserve all later verbatim user messages across /compact (merging any
        // previously pinned user messages from an earlier compaction anchor).
        let mut preserved_users: Vec<String> = Vec::new();
        let mut seen_users: HashSet<String> = HashSet::new();
        if let Some(prev_anchor) = self.db.get_setting(&format!("compaction_anchor:{cid}")) {
            if let Some(arr) = prev_anchor
                .get("preserved_user_messages")
                .and_then(|v| v.as_array())
            {
                for u in arr.iter().filter_map(|v| v.as_str()) {
                    let t = u.trim();
                    if !t.is_empty() && seen_users.insert(t.to_string()) {
                        preserved_users.push(t.to_string());
                    }
                }
            }
        }
        for m in &msgs {
            let is_hidden = m["hidden"]
                .as_bool()
                .or_else(|| m["hidden"].as_i64().map(|n| n != 0))
                .unwrap_or(false);
            if m["role"].as_str() != Some("user") || is_hidden {
                continue;
            }
            if root_id.as_deref() == m["id"].as_str() {
                continue;
            }
            let content = m["content"].as_str().unwrap_or("").trim();
            if !is_framework_injected_user_message(content)
                && seen_users.insert(content.to_string())
            {
                preserved_users.push(content.to_string());
            }
        }

        let (digest, _, _) = build_resume_history(&self.db, cid, &exclude, 24_000, true);
        if digest.is_empty() && preserved_users.is_empty() {
            return;
        }
        let summary = if digest.is_empty() {
            String::new()
        } else {
            let prompt = format!(
                "The INITIAL USER REQUEST and all later user messages of this conversation are preserved verbatim separately and do NOT need repeating.\n\
                 Produce a dense technical handoff snapshot using these 4 concise sections:\n\
                 1. Active Constraints & Exclusions (explicitly note any reversed or superseded preferences)\n\
                 2. Completed Work & Verified Outputs (exact exit codes, test results, commands run)\n\
                 3. Modified Files & Exact Identifiers (paths, symbols, versions)\n\
                 4. Open Items & Blockers\n\
                 Plain text, no preamble:\n\n{digest}"
            );
            self.one_shot_completion(upstream, &prompt, 1_500)
                .await
                .unwrap_or_else(|| truncate_chars(&digest, 6_000))
        };
        let _ = self.db.set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({
                "after_msg_id": last_id,
                "summary": summary,
                "preserved_user_messages": preserved_users,
                "ts": now_ts(),
            }),
        );
        self.invalidate_live_transcript(cid);
        let mut cu = serde_json::Map::new();
        cu.insert("context_used".to_string(), json!(0));
        let _ = self.db.update_conversation_fields(cid, &cu);
    }

    pub(in crate::agent) async fn compact_turn_messages(
        &self,
        cid: &str,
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
        let orig_split = messages.len().saturating_sub(4);
        let mut split_at = orig_split;
        while split_at > body_start && messages[split_at]["role"].as_str() == Some("tool") {
            split_at -= 1;
        }
        if split_at == body_start && messages[split_at]["role"].as_str() == Some("tool") {
            split_at = orig_split;
            while split_at < messages.len() && messages[split_at]["role"].as_str() == Some("tool") {
                split_at += 1;
            }
        }
        if split_at >= messages.len() || split_at <= body_start {
            return;
        }
        let old_tokens = estimate_messages_tokens(messages);
        tracing::warn!(
            cid = %cid,
            old_tokens,
            msg_count = messages.len(),
            split_at,
            "kv_diag: compact_turn_messages TRIGGERED (rewriting prefix)"
        );
        crate::llama_slots::record_slot_event(
            "compact_turn_messages",
            format!("cid={cid} old_tokens={old_tokens} split_at={split_at}"),
        );
        {
            let mut g = lock_unpoison(turn);
            g.emit(
                "compaction",
                json!({"active": true, "mode": "auto", "detail": "Compacting mid-turn context…"}),
            );
        }
        let middle = &messages[body_start..split_at];
        let preserved_users = extract_preserved_user_messages(middle);
        let digest = build_compaction_digest(middle);
        if digest.trim().is_empty() && preserved_users.is_empty() {
            let mut g = lock_unpoison(turn);
            g.emit("compaction", json!({"active": false, "mode": "auto"}));
            return;
        }
        let summary = if digest.trim().is_empty() {
            "No intermediate tool/assistant work recorded before this point.".to_string()
        } else {
            let summary_prompt = format!(
                "You are compressing the work performed during an active coding session. The system prompt, INITIAL USER REQUEST, and all later user messages are preserved verbatim separately and do NOT need repeating.\n\
                 Produce a dense factual checkpoint using these 4 concise sections:\n\
                 1. Active Constraints & Exclusions (explicitly note any reversed or superseded preferences)\n\
                 2. Completed Work & Verified Outputs (exact exit codes, test results, commands run)\n\
                 3. Modified Files & Exact Identifiers (paths, symbols, versions, numbers)\n\
                 4. Open Items & Blockers\n\
                 Omit pleasantries. Plain text, no preamble:\n\n{}",
                truncate_chars(&digest, 24_000)
            );
            self.one_shot_completion(upstream, &summary_prompt, 1_500)
                .await
                .unwrap_or_else(|| truncate_chars(&digest, 6_000))
        };

        let tail: Vec<Value> = messages[split_at..].to_vec();
        rebuild_compacted_messages_with_users(
            messages,
            &sys,
            root.as_ref(),
            &preserved_users,
            &summary,
            &tail,
        );
        let new_tokens = estimate_messages_tokens(messages);
        let mut cu = serde_json::Map::new();
        cu.insert("context_used".to_string(), json!(new_tokens as i64));
        let _ = self.db.update_conversation_fields(cid, &cu);
        {
            let mut g = lock_unpoison(turn);
            g.emit(
                "compaction",
                json!({
                    "active": false,
                    "mode": "auto",
                    "done": true,
                    "old_tokens": old_tokens,
                    "new_tokens": new_tokens,
                }),
            );
        }
    }
}

pub(crate) fn estimate_messages_tokens(messages: &[Value]) -> usize {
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
