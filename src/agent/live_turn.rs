//! Live turn state, SSE event broadcast buffer, and pending tool approvals.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot, Notify};
use uuid::Uuid;

use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::loop_detector::ThinkingLoopDetector;

#[derive(Clone)]
pub struct PendingApproval {
    pub id: String,
    pub conversation_id: String,
    pub tool_name: String,
    pub args: Value,
    pub diff: String,
    pub created_at: f64,
    pub(super) tx: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
}

impl PendingApproval {
    pub(super) fn new_with_sender(
        id: String,
        conversation_id: String,
        tool_name: String,
        args: Value,
        diff: String,
        created_at: f64,
        tx: oneshot::Sender<bool>,
    ) -> Self {
        Self {
            id,
            conversation_id,
            tool_name,
            args,
            diff,
            created_at,
            tx: Arc::new(Mutex::new(Some(tx))),
        }
    }

    pub fn resolve(&self, approved: bool) -> bool {
        if let Some(tx) = lock_unpoison(&self.tx).take() {
            let _ = tx.send(approved);
            return true;
        }
        false
    }

    pub fn to_public_json(&self) -> Value {
        json!({
            "approval_id": self.id,
            "conversation_id": self.conversation_id,
            "name": self.tool_name,
            "tool_name": self.tool_name,
            "args": self.args,
            "diff": self.diff,
            "created_at": self.created_at,
        })
    }
}

#[derive(Clone)]
pub struct PendingQuestion {
    pub id: String,
    pub conversation_id: String,
    pub tool_call_id: String,
    pub title: String,
    pub questions: Vec<Value>,
    pub created_at: f64,
    pub(super) tx: Arc<Mutex<Option<oneshot::Sender<Option<Value>>>>>,
}

impl PendingQuestion {
    pub(super) fn new_with_sender(
        id: String,
        conversation_id: String,
        tool_call_id: String,
        title: String,
        questions: Vec<Value>,
        created_at: f64,
        tx: oneshot::Sender<Option<Value>>,
    ) -> Self {
        Self {
            id,
            conversation_id,
            tool_call_id,
            title,
            questions,
            created_at,
            tx: Arc::new(Mutex::new(Some(tx))),
        }
    }

    pub fn resolve(&self, answer: Option<Value>) -> bool {
        if let Some(tx) = lock_unpoison(&self.tx).take() {
            let _ = tx.send(answer);
            return true;
        }
        false
    }

    pub fn to_public_json(&self) -> Value {
        json!({
            "question_id": self.id,
            "conversation_id": self.conversation_id,
            "tool_call_id": self.tool_call_id,
            "title": self.title,
            "questions": self.questions,
            "created_at": self.created_at,
        })
    }
}

/// Live overlay payload for a running turn: (content, thinking, model_label,
/// tools, steps). Factored out to satisfy clippy::type_complexity (audit L3).
pub type LiveTurnOverlay = (String, String, String, Vec<Value>, Vec<Value>);

pub struct LiveTurn {
    pub turn_id: String,
    pub conversation_id: String,
    pub gen: u64,
    pub prompt: String,
    pub force_compact: bool,
    pub force_approve: bool,
    pub model_label: String,
    pub provider_label: String,
    pub assistant_msg_id: String,
    pub content: String,
    pub thinking: String,
    pub tools: Vec<Value>,
    pub steps: Vec<Value>,
    pub edited_file_order: Vec<String>,
    pub file_snapshots: HashMap<String, Option<String>>,
    /// v5.1.4: backup sets written for this turn (set dirs), so post-turn
    /// cleanup can drop subagent-child sets immediately.
    pub backup_sets: Vec<String>,
    pub file_changes: Vec<Value>,
    pub shared_files: Vec<Value>,
    pub total_tokens: u64,
    pub history: Vec<(String, Value)>,
    pub tx: broadcast::Sender<(String, Value)>,
    pub done: bool,
    pub cancelled: bool,
    pub interrupt_for_queue: bool,
    pub interrupted_for_queue: bool,
    pub running_tools: usize,
    pub status_phase: Option<Value>,
    pub cancel_notify: Arc<Notify>,
    /// v5.8.1: per-turn registry of non-persistent background commands started
    /// by `run_command`. Cancelling or steering a turn terminates these without
    /// waiting for the shell's own synchronous wait to finish.
    pub bg_commands: Arc<Mutex<Vec<String>>>,
    /// v5.2.1: anti-loop detection for streaming thinking output.
    pub loop_detector: ThinkingLoopDetector,
    /// v5.10.12: anti-loop detection for VISIBLE content output (pre-tool
    /// headers). The thinking detector never sees `content` deltas, so a model
    /// repeating the same visible header across steps was invisible to it.
    pub content_loop_detector: ThinkingLoopDetector,
    /// v5.2.1: a loop was detected this turn — the next LLM request gets the
    /// hidden LOOP-RECOVERY notice prepended so the model breaks the cycle.
    pub loop_notice_pending: bool,
    /// v5.24.0: profile-aware default for repetition detection (ON for
    /// `LocalQuantized`, OFF for remote frontier APIs unless overridden by env).
    pub loop_detection_local: bool,
    /// v5.17.3 sticky: whether the current LLM step has already emitted
    /// visible text. Reset to `false` at the start of each step so the
    /// first chunk of a new step replaces (not appends to) the previous
    /// burst in `content`; steps that emit no text never set it, so the
    /// previous burst stays in `content` (and on screen).
    pub step_text_started: bool,
    /// Per-turn read-file `(mtime_ms, byte_len)` stamps for stale-edit detection.
    pub read_file_stamps: HashMap<String, (u64, u64)>,
    /// Optional per-turn tool-step cap override (used by `invoke_subagent` MaxSteps).
    pub max_steps_override: Option<u32>,
}

impl LiveTurn {
    pub fn new(cid: &str, gen: u64, prompt: &str, force_compact: bool) -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            turn_id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            conversation_id: cid.to_string(),
            gen,
            prompt: prompt.to_string(),
            force_compact,
            force_approve: false,
            model_label: String::new(),
            provider_label: String::new(),
            assistant_msg_id: String::new(),
            content: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            steps: Vec::new(),
            edited_file_order: Vec::new(),
            file_snapshots: HashMap::new(),
            backup_sets: Vec::new(),
            file_changes: Vec::new(),
            shared_files: Vec::new(),
            total_tokens: 0,
            history: Vec::new(),
            tx,
            done: false,
            cancelled: false,
            interrupt_for_queue: false,
            interrupted_for_queue: false,
            running_tools: 0,
            status_phase: None,
            cancel_notify: Arc::new(Notify::new()),
            bg_commands: Arc::new(Mutex::new(Vec::new())),
            loop_detector: ThinkingLoopDetector::new(),
            content_loop_detector: ThinkingLoopDetector::new(),
            loop_notice_pending: false,
            loop_detection_local: false,
            step_text_started: false,
            read_file_stamps: HashMap::new(),
            max_steps_override: None,
        }
    }

    pub fn emit(&mut self, event: &str, mut data: Value) {
        if let Some(obj) = data.as_object_mut() {
            obj.entry("gen").or_insert_with(|| json!(self.gen));
        }
        let mut coalesced = false;
        if matches!(event, "text" | "thought") {
            if let Some((last_ev, last_val)) = self.history.last_mut() {
                if last_ev == event {
                    if let (Some(prev_d), Some(new_d)) = (
                        last_val.get("delta").and_then(|v| v.as_str()),
                        data.get("delta").and_then(|v| v.as_str()),
                    ) {
                        // Cap coalesced delta entry at 16 KiB to avoid O(N^2) reallocations on huge turns.
                        if prev_d.len().saturating_add(new_d.len()) <= 16_384 {
                            let mut merged = String::with_capacity(prev_d.len() + new_d.len());
                            merged.push_str(prev_d);
                            merged.push_str(new_d);
                            if let Some(o) = last_val.as_object_mut() {
                                o.insert("delta".to_string(), Value::String(merged));
                                coalesced = true;
                            }
                        }
                    }
                }
            }
        }
        if !coalesced {
            self.history.push((event.to_string(), data.clone()));
            if self.history.len() > 2000 {
                self.history.drain(..self.history.len() - 2000);
            }
        }
        let _ = self.tx.send((event.to_string(), data));
    }

    /// Allocate a unique UI/history tool ID within this turn so models or
    /// fallback parsers that emit repeated IDs across steps (e.g. `call_1`,
    /// `call_0`, `call_rec_1`, or empty) never collide in `tools` or `segments`.
    pub fn allocate_unique_tool_id(&self, raw_id: &str) -> String {
        let base = raw_id.trim();
        let base = if base.is_empty() { "call" } else { base };
        let exists = |cand: &str| {
            self.tools
                .iter()
                .any(|t| t.get("id").and_then(|v| v.as_str()) == Some(cand))
        };
        if !exists(base) {
            return base.to_string();
        }
        let mut seq = self.tools.len() + 1;
        loop {
            let candidate = format!("{base}#{seq}");
            if !exists(&candidate) {
                return candidate;
            }
            seq += 1;
        }
    }

    /// Record a newly started tool call into `self.tools`, increment
    /// `running_tools`, and emit the `tool_call` SSE event. Returns
    /// `tool_entry_idx`.
    pub fn push_running_tool(
        &mut self,
        raw_tc_id: &str,
        name: &str,
        args: &Value,
        subagent_run_id: Option<&str>,
    ) -> usize {
        let ui_tc_id = self.allocate_unique_tool_id(raw_tc_id);
        self.running_tools += 1;
        let mut entry = json!({
            "id": ui_tc_id,
            "name": name,
            "args": args,
            "status": "running",
            "result": "",
            "error": "",
        });
        if let Some(rid) = subagent_run_id {
            entry["subagent_run_id"] = json!(rid);
        }
        self.tools.push(entry);
        let idx = self.tools.len() - 1;
        let ev_entry = self.tools[idx].clone();
        self.emit("tool_call", ev_entry);
        idx
    }

    pub fn build_live_segments(&self) -> Vec<Value> {
        let mut segments = Vec::new();
        if !self.thinking.is_empty() {
            segments.push(json!({"type": "thinking", "text": self.thinking}));
        }
        for t in &self.tools {
            if let Some(tid) = t.get("id").and_then(|v| v.as_str()) {
                segments.push(json!({"type": "tool", "tool_id": tid}));
            }
        }
        if !self.steps.is_empty() {
            segments.push(json!({"type": "steps", "steps": self.steps}));
        }
        if !self.file_changes.is_empty() {
            let ta: i64 = self
                .file_changes
                .iter()
                .filter_map(|f| f["added"].as_i64())
                .sum();
            let tr: i64 = self
                .file_changes
                .iter()
                .filter_map(|f| f["removed"].as_i64())
                .sum();
            segments.push(json!({
                "type": "file_changes",
                "files": self.file_changes,
                "total_added": ta,
                "total_removed": tr,
                "prompt": truncate_chars(&self.prompt, 140),
            }));
        }
        if !self.shared_files.is_empty() {
            segments.push(json!({"type": "shared_files", "files": self.shared_files}));
        }
        // v5.10.13: NO `type: "text"` segment here. `content` is already
        // exposed separately (live_turn_msg_overlay / GET overlay), and
        // renderMessageNode renders a segments text entry AND the top-level
        // `content` fallback, so including it here doubled every pre-tool
        // header on refresh/reconnect — the exact "frontend looping" report.
        // The SSE `text` delta path builds its own segments live; the
        // overlay only needs to supply content/tools/steps.
        segments
    }

    pub fn snapshot(&self, pending: Vec<Value>) -> Value {
        json!({
            "turn_id": self.turn_id,
            "gen": self.gen,
            "assistant_msg_id": self.assistant_msg_id,
            "model": self.model_label,
            "provider": self.provider_label,
            "content": self.content,
            "thinking": self.thinking,
            "tools": self.tools,
            "steps": self.steps,
            "file_changes": self.file_changes,
            "shared_files": self.shared_files,
            "done": self.done,
            "running_tools": self.running_tools,
            "status_phase": self.status_phase,
            "pending_approvals": pending,
        })
    }
}

pub(crate) const MAX_TOOL_RESULT_PREVIEW_BYTES: usize = 64 * 1024;

/// Cap a tool result string before storing/emitting it in `LiveTurn` previews
/// (full output is still pushed onto the model request transcript).
pub(crate) fn truncate_tool_result_preview(s: &str) -> String {
    if s.len() <= MAX_TOOL_RESULT_PREVIEW_BYTES {
        return s.to_string();
    }
    let cut = super::sanitize::floor_char_boundary(s, MAX_TOOL_RESULT_PREVIEW_BYTES);
    let total = s.len();
    format!(
        "{}\n... [truncated for live preview, {total} bytes total]",
        &s[..cut]
    )
}

/// Cancel-safe waiter that resolves immediately if the turn is already
/// cancelled or interrupted for a queued prompt. Enables the `Notify` waiter
/// BEFORE locking `turn` and checking the flags so no wakeup can be lost.
pub(crate) async fn wait_turn_cancel(turn: &Arc<Mutex<LiveTurn>>) {
    let notify = lock_unpoison(turn).cancel_notify.clone();
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let g = lock_unpoison(turn);
            if g.cancelled || g.interrupted_for_queue {
                return;
            }
        }
        notified.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_running_tool_assigns_unique_ids_when_raw_ids_repeat() {
        let mut turn = LiveTurn::new("cid-1", 1, "check files", false);
        let idx0 = turn.push_running_tool("call_1", "read_file", &json!({"path": "a.rs"}), None);
        turn.tools[idx0]["status"] = json!("done");
        let idx1 = turn.push_running_tool("call_1", "edit_file", &json!({"path": "a.rs"}), None);
        let idx2 = turn.push_running_tool("", "run_command", &json!({"CommandLine": "ls"}), None);

        assert_eq!(turn.tools.len(), 3);
        let id0 = turn.tools[idx0]["id"].as_str().unwrap();
        let id1 = turn.tools[idx1]["id"].as_str().unwrap();
        let id2 = turn.tools[idx2]["id"].as_str().unwrap();
        assert_eq!(id0, "call_1");
        assert_ne!(id1, id0);
        assert_ne!(id2, id0);
        assert_ne!(id2, id1);

        let segs = turn.build_live_segments();
        let tool_seg_ids: Vec<&str> = segs
            .iter()
            .filter(|s| s["type"].as_str() == Some("tool"))
            .filter_map(|s| s["tool_id"].as_str())
            .collect();
        assert_eq!(tool_seg_ids, vec![id0, id1, id2]);
    }
}
