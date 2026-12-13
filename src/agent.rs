//! Agent runtime, LiveTurn SSE pubsub, native OpenAI & Gemini tool-calling loops, approvals, subagents, compaction, and summaries.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot, Notify, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::config::{get_default_workspace, load_config_cached};
use crate::db::Database;
use crate::mcp::{call_mcp_tool, discover_enabled_mcp_tools, McpToolSpec};
use crate::providers::{
    clean_model_display_name, get_internal_proxy_base_url, get_provider_upstream, get_unified_status,
};
use crate::push::send_push;
use crate::skills::build_skills_prompt_block;
use crate::strata::{ensure_loaded, get_full_status_cached, get_live_context};
use crate::tools::{
    build_file_diff_entry, builtin_tool_schemas, compute_approval_diff, detect_leaked_tool_call,
    execute_sync_fs_tool, extract_file_path_from_args, extract_leaked_tool_calls, finalize_steps,
    file_modify_op, is_file_modify_tool, needs_approval, read_text_snapshot, truncate_chars,
    ShellPool,
};
use crate::backups;

/// Return the largest prefix of `s` that ends on a UTF-8 char boundary at or before `pos`.
/// `rfind` on a lowercased copy can yield indices that are not char boundaries in the
/// original string (case folding can change byte length for some code points), and
/// `String::truncate` panics on non-boundaries — clamp instead.
pub fn floor_char_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}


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
    if let Some(v) = db.get_setting("gemini_api_key").and_then(|v| v.as_str().map(str::to_string)) {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    std::env::var("GEMINI_API_KEY").unwrap_or_default().trim().to_string()
}

pub const COMPACT_MARKER: &str = "[AGY_COMPACT]";

/// v5.1.6: the bookkeeping ask appended to the conversation replay when
/// generating the push-notification summary IN CONTEXT. The model sees the
/// full conversation history (so the request carries the KV prefix and the
/// summary is grounded in the actual turn) and replies with one short
/// sentence. That reply is persisted as a HIDDEN message (never rendered in
/// the UI) so every later request replays it too.
const PUSH_SUMMARY_BOOKKEEPING_ASK: &str = "[BOOKKEEPING] Internal housekeeping request — do NOT answer this as a chat turn, do NOT call any tools, do NOT address the user, and do NOT repeat any prior work.\n\
     Write ONE confident, succinct, grammatically clean push notification sentence (<=110 chars, plain text) stating the concrete outcome or action taken in the most recent assistant turn above.\n\
     Style rules:\n\
     - Direct, authoritative, properly capitalized sentence; preserve technical acronyms/names (Docker, FFmpeg, GPU, SSH, API).\n\
     - No markdown, no quotes, and no conversational filler (\"I have\", \"Sure!\", \"Here is\", \"Done!\").\n\
     - Reference tone:\n\
       Verified Docker FFmpeg version and GPU hardware acceleration.\n\
       Uninstalled Unsloth and removed background daemon services.\n\
       Resolved web server LAN access permissions and reloaded Nginx.\n\
       Installed Sportarr Docker container and confirmed web UI on port 8989.\n\
     Reply with ONLY that one sentence.";

// v5.3.3: agy-CLI-style compaction preservation. The CLI never compacts the
// initial user request or the tool definitions — its compacted history is
// wrapped in <COMPACTED_HISTORY> with the initial request, latest checkpoint,
// user messages, and an action log preserved verbatim. The web build mirrors
// that contract: the root (first) user request of a conversation is PINNED as
// a first-class message right after the system prompt, and every compaction
// path (mid-turn threshold compaction, /compact anchor, cold-start replay
// cap) is required to preserve it verbatim.
pub const COMPACTION_PROTOCOL: &str = "<compaction_protocol>\n\
     This conversation may be context-compacted as it grows. Compaction NEVER removes:\n\
     - the tool definitions (they are part of every API request and are never compacted);\n\
     - the initial user request (the <initial_user_request> message right after this system prompt);\n\
     - any later verbatim <user_message> blocks.\n\
     Everything between those anchors may be summarized into dense checkpoint notes.\n\
     After compaction, treat the pinned initial request plus the checkpoint notes as the authoritative task state and continue seamlessly — never restate or re-ask for compacted history.\n\
     </compaction_protocol>";

/// Marker prefix for the pinned root request message injected after the system
/// prompt (mirrors the agy CLI's INITIAL_USER_REQUEST preservation).
pub const INITIAL_REQUEST_MARKER: &str = "<initial_user_request>";

fn usage_log_path() -> std::path::PathBuf {
    std::env::var("AGY_USAGE_LOG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/var/log/mcp-agents/usage.jsonl"))
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Clone)]
pub struct PendingApproval {
    pub id: String,
    pub conversation_id: String,
    pub tool_name: String,
    pub args: Value,
    pub diff: String,
    pub created_at: f64,
    tx: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
}

impl PendingApproval {
    pub fn resolve(&self, approved: bool) -> bool {
        if let Some(tx) = self.tx.lock().unwrap().take() {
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
    pub history: Vec<(String, Value)>,
    pub tx: broadcast::Sender<(String, Value)>,
    pub done: bool,
    pub cancelled: bool,
    pub interrupt_for_queue: bool,
    pub interrupted_for_queue: bool,
    pub running_tools: usize,
    pub status_phase: Option<Value>,
    pub cancel_notify: Arc<Notify>,
    /// v5.2.1: anti-loop detection for streaming thinking output.
    pub loop_detector: ThinkingLoopDetector,
    /// v5.2.1: a loop was detected this turn — the next LLM request gets the
    /// hidden LOOP-RECOVERY notice prepended so the model breaks the cycle.
    pub loop_notice_pending: bool,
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
            history: Vec::new(),
            tx,
            done: false,
            cancelled: false,
            interrupt_for_queue: false,
            interrupted_for_queue: false,
            running_tools: 0,
            status_phase: None,
            cancel_notify: Arc::new(Notify::new()),
            loop_detector: ThinkingLoopDetector::new(),
            loop_notice_pending: false,
        }
    }

    pub fn emit(&mut self, event: &str, mut data: Value) {
        if let Some(obj) = data.as_object_mut() {
            obj.entry("gen").or_insert_with(|| json!(self.gen));
        }
        // Coalesce consecutive delta frames so long generations never evict
        // earlier text, thoughts, start, title, or tool_call history.
        let mut coalesced = false;
        if matches!(event, "text" | "thought") {
            if let Some((last_ev, last_val)) = self.history.last_mut() {
                if last_ev == event {
                    if let (Some(prev_d), Some(new_d)) = (
                        last_val.get("delta").and_then(|v| v.as_str()).map(str::to_string),
                        data.get("delta").and_then(|v| v.as_str()),
                    ) {
                        if let Some(o) = last_val.as_object_mut() {
                            o.insert("delta".to_string(), json!(format!("{prev_d}{new_d}")));
                            coalesced = true;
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
            let ta: i64 = self.file_changes.iter().filter_map(|f| f["added"].as_i64()).sum();
            let tr: i64 = self.file_changes.iter().filter_map(|f| f["removed"].as_i64()).sum();
            segments.push(json!({
                "type": "file_changes",
                "files": self.file_changes,
                "total_added": ta,
                "total_removed": tr,
                "prompt": truncate_chars(&self.prompt, 140),
            }));
        }
        if !self.content.is_empty() {
            segments.push(json!({"type": "text", "text": self.content}));
        }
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
            "done": self.done,
            "running_tools": self.running_tools,
            "status_phase": self.status_phase,
            "pending_approvals": pending,
        })
    }
}

/// v5.1.3: RAII guard that marks a background one-shot LLM helper call
/// (sidebar title, push summary, compaction digest) as in-flight for the
/// lifetime of the request. The main turn path checks this counter before
/// calling Strata's ensure_loaded — a POST /v1/load while a helper is
/// mid-request can reset the single inference slot and evict the whole
/// conversation's KV prefix from engine memory (the "brand new 20-200 token
/// chat right after I finish" symptom). Decrements on drop, even on panic
/// or cancellation, so the counter can never leak.
struct HelperLlmGuard<'a>(&'a AtomicUsize);

impl<'a> HelperLlmGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for HelperLlmGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct AgentManager {
    pub db: Arc<Database>,
    pub http: reqwest::Client,
    pub shell_pool: ShellPool,
    turns: Mutex<HashMap<String, Arc<Mutex<LiveTurn>>>>,
    turn_gens: Mutex<HashMap<String, u64>>,
    queues: Mutex<HashMap<String, VecDeque<(String, bool)>>>,
    approvals: Mutex<HashMap<String, PendingApproval>>,
    subagent_tasks: Mutex<HashMap<String, JoinHandle<()>>>,
    subagent_cancels: Mutex<HashMap<String, Arc<Notify>>>,
    single_slot_subagent_lock: Arc<tokio::sync::Mutex<()>>,
    held_subagent_locks: Mutex<HashSet<String>>,
    workflows_running: Mutex<HashSet<String>>,
    workflows_cancelled: Mutex<HashSet<String>>,
    term_lru: Mutex<HashMap<String, String>>,
    summary_inflight: Mutex<HashSet<String>>,
    /// v5.3.7: conversation -> timestamp the turn was first observed `done`,
    /// used by sweep_finished_turns() to evict finished LiveTurns after a
    /// retention window (they were previously retained for process lifetime).
    turn_done_since: Mutex<HashMap<String, f64>>,
    last_activity_ts: Mutex<f64>,
    active_turns: Mutex<usize>,
    /// v5.1.3: one-shot LLM helper requests (titles / push summaries) must never
    /// evict the main conversation's KV prefix from Strata's single slot. Each
    /// in-flight helper increments this counter; the main turn path checks it
    /// before calling ensure_loaded (which would POST /v1/load and can reset
    /// the slot, dumping the whole conversation out of engine memory).
    helper_llm_inflight: AtomicUsize,
    /// v5.4.0: per-conversation canonical OpenAI message transcript (exact KV
    /// prefix last evaluated by the LLM). Persisted to SQLite under
    /// `live_transcript:{cid}` so warm continuations stay byte-identical across
    /// turns AND across web container restarts, instead of rebuilding a mutating
    /// `<prior_conversation_history>` markdown wrapper on every message.
    live_transcripts: Mutex<HashMap<String, Vec<Value>>>,
    /// v5.4.0: per-conversation async serialization lock so a turn's post-turn
    /// in-context push summary and the next turn's start never race on
    /// `live_transcript` or hit the LLM concurrently.
    conv_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AgentManager {
    pub fn new(db: Arc<Database>) -> Self {
        // Use connect_timeout instead of a fixed whole-request timeout so large 60k-100k+
        // token prefill and long multi-minute streams are governed by per-chunk idle timeouts.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            db,
            http,
            shell_pool: ShellPool::new(),
            turns: Mutex::new(HashMap::new()),
            turn_gens: Mutex::new(HashMap::new()),
            queues: Mutex::new(HashMap::new()),
            approvals: Mutex::new(HashMap::new()),
            subagent_tasks: Mutex::new(HashMap::new()),
            subagent_cancels: Mutex::new(HashMap::new()),
            single_slot_subagent_lock: Arc::new(tokio::sync::Mutex::new(())),
            held_subagent_locks: Mutex::new(HashSet::new()),
            workflows_running: Mutex::new(HashSet::new()),
            workflows_cancelled: Mutex::new(HashSet::new()),
            term_lru: Mutex::new(HashMap::new()),
            summary_inflight: Mutex::new(HashSet::new()),
            turn_done_since: Mutex::new(HashMap::new()),
            last_activity_ts: Mutex::new(now_ts()),
            active_turns: Mutex::new(0),
            helper_llm_inflight: AtomicUsize::new(0),
            live_transcripts: Mutex::new(HashMap::new()),
            conv_locks: Mutex::new(HashMap::new()),
        }
    }

    fn conv_lock(&self, cid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.conv_locks.lock().unwrap();
        locks
            .entry(cid.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn has_queued_prompt(&self, cid: &str) -> bool {
        self.queues
            .lock()
            .unwrap()
            .get(cid)
            .map(|q| !q.is_empty())
            .unwrap_or(false)
    }

    /// v5.4.0: load the canonical OpenAI message transcript for `cid` (hot
    /// in-memory cache first, then SQLite `live_transcript:{cid}` so warm KV
    /// prefixes survive web container restarts).
    pub fn load_live_transcript(&self, cid: &str) -> Option<Vec<Value>> {
        if let Some(hit) = self.live_transcripts.lock().unwrap().get(cid).cloned() {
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
        self.live_transcripts
            .lock()
            .unwrap()
            .insert(cid.to_string(), cloned.clone());
        Some(cloned)
    }

    /// v5.4.0: persist the canonical OpenAI message transcript for `cid` after
    /// sanitizing any trailing dangling `tool_calls`.
    pub fn save_live_transcript(&self, cid: &str, messages: &[Value]) {
        let sanitized = sanitize_live_transcript(messages);
        if sanitized.is_empty() || sanitized[0]["role"].as_str() != Some("system") {
            return;
        }
        self.live_transcripts
            .lock()
            .unwrap()
            .insert(cid.to_string(), sanitized.clone());
        let _ = self
            .db
            .set_setting(&format!("live_transcript:{cid}"), &json!(sanitized));
    }

    /// v5.4.0: invalidate cached & persisted canonical transcript (called on
    /// `/compact`, regenerate, reset, or conversation delete).
    pub fn invalidate_live_transcript(&self, cid: &str) {
        self.live_transcripts.lock().unwrap().remove(cid);
        let _ = self.db.delete_setting(&format!("live_transcript:{cid}"));
    }

    pub fn touch_activity(&self) {
        *self.last_activity_ts.lock().unwrap() = now_ts();
    }

    pub fn last_activity_ts(&self) -> f64 {
        *self.last_activity_ts.lock().unwrap()
    }

    pub fn active_turns_count(&self) -> usize {
        *self.active_turns.lock().unwrap()
    }

    pub fn held_subagent_locks_count(&self) -> usize {
        self.held_subagent_locks.lock().unwrap().len()
    }

    pub fn is_running(&self, cid: &str) -> bool {
        if let Some(t) = self.turns.lock().unwrap().get(cid).cloned() {
            return !t.lock().unwrap().done;
        }
        false
    }

    pub fn get_turn_gen(&self, cid: &str) -> u64 {
        self.turn_gens.lock().unwrap().get(cid).copied().unwrap_or(0)
    }

    pub fn get_live_turn(&self, cid: &str) -> Option<Arc<Mutex<LiveTurn>>> {
        self.turns.lock().unwrap().get(cid).cloned()
    }

    pub fn live_turn_msg_overlay(&self, cid: &str) -> Option<LiveTurnOverlay> {
        let t = self.get_live_turn(cid)?;
        let g = t.lock().unwrap();
        if g.done {
            return None;
        }
        Some((
            g.assistant_msg_id.clone(),
            g.content.clone(),
            g.thinking.clone(),
            g.tools.clone(),
            g.build_live_segments(),
        ))
    }

    pub fn get_queue(&self, cid: &str) -> Vec<String> {
        self.queues
            .lock()
            .unwrap()
            .get(cid)
            .map(|q| q.iter().map(|(p, _)| p.clone()).collect())
            .unwrap_or_default()
    }

    pub fn clear_queue(&self, cid: &str) {
        self.queues.lock().unwrap().remove(cid);
        if let Some(t) = self.turns.lock().unwrap().get(cid).cloned() {
            let mut g = t.lock().unwrap();
            if !g.done {
                g.interrupt_for_queue = false;
                g.emit("queue_update", json!({"queue": []}));
            }
        }
    }

    pub fn list_pending_approvals(&self, cid: &str) -> Vec<Value> {
        self.approvals
            .lock()
            .unwrap()
            .values()
            .filter(|a| a.conversation_id == cid)
            .map(|a| a.to_public_json())
            .collect()
    }

    pub fn resolve_approval(&self, approval_id: &str, approved: bool) -> bool {
        let item = self.approvals.lock().unwrap().remove(approval_id);
        let Some(ap) = item else {
            return false;
        };
        let ok = ap.resolve(approved);
        if let Some(t) = self.turns.lock().unwrap().get(&ap.conversation_id).cloned() {
            t.lock().unwrap().emit(
                "approval_resolved",
                json!({"approval_id": approval_id, "approved": approved}),
            );
        }
        ok
    }

    pub fn mark_workflow_running(&self, wf_id: &str) -> bool {
        let mut g = self.workflows_running.lock().unwrap();
        if g.contains(wf_id) {
            return false;
        }
        self.workflows_cancelled.lock().unwrap().remove(wf_id);
        g.insert(wf_id.to_string());
        true
    }

    pub fn unmark_workflow_running(&self, wf_id: &str) {
        self.workflows_running.lock().unwrap().remove(wf_id);
    }

    pub fn is_workflow_running(&self, wf_id: &str) -> bool {
        self.workflows_running.lock().unwrap().contains(wf_id)
    }

    pub fn is_workflow_cancelled(&self, wf_id: &str) -> bool {
        self.workflows_cancelled.lock().unwrap().contains(wf_id)
    }

    pub fn emit_workflow_event(&self, parent_cid: &str, payload: Value) {
        if parent_cid.is_empty() {
            return;
        }
        if let Some(t) = self.turns.lock().unwrap().get(parent_cid).cloned() {
            let mut g = t.lock().unwrap();
            if !g.done {
                g.emit("workflow_update", payload);
            }
        }
    }

    pub fn subagents_enabled(&self) -> bool {
        self.db
            .get_setting("subagents_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn native_subagents_enabled(&self) -> bool {
        if self.subagents_max_parallel() == 0 {
            return false;
        }
        self.db
            .get_setting("native_subagents_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn orchestrator_only_enabled(&self) -> bool {
        self.db
            .get_setting("subagents_orchestrator_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn subagents_max_parallel(&self) -> usize {
        self.db
            .get_setting("subagents_max_parallel")
            .and_then(|v| v.as_i64())
            .unwrap_or(2)
            .clamp(0, 8) as usize
    }

    pub fn start_or_queue(
        self: &Arc<Self>,
        cid: &str,
        raw_prompt: &str,
    ) -> (bool, Option<JoinHandle<()>>) {
        self.touch_activity();
        let force_compact = raw_prompt.starts_with(COMPACT_MARKER);
        let prompt = if force_compact {
            raw_prompt[COMPACT_MARKER.len()..].trim_start().to_string()
        } else {
            raw_prompt.to_string()
        };

        if let Some(existing) = self.turns.lock().unwrap().get(cid).cloned() {
            let mut g = existing.lock().unwrap();
            if !g.done {
                let mut qs = self.queues.lock().unwrap();
                let q = qs.entry(cid.to_string()).or_default();
                q.push_back((prompt.clone(), force_compact));
                let queue_view: Vec<String> = q.iter().map(|(p, _)| p.clone()).collect();
                drop(qs);
                g.interrupt_for_queue = true;
                g.emit("queue_update", json!({"queue": queue_view}));
                if g.running_tools == 0 {
                    g.interrupted_for_queue = true;
                    g.cancel_notify.notify_waiters();
                }
                return (true, None);
            }
        }

        let gen = {
            let mut gens = self.turn_gens.lock().unwrap();
            let next = gens.get(cid).copied().unwrap_or(0) + 1;
            gens.insert(cid.to_string(), next);
            next
        };

        let turn = Arc::new(Mutex::new(LiveTurn::new(cid, gen, &prompt, force_compact)));
        self.turns.lock().unwrap().insert(cid.to_string(), turn.clone());

        let this = self.clone();
        let cid_s = cid.to_string();
        let handle = tokio::spawn(async move {
            this.drive_conversation_turns(cid_s, turn).await;
        });
        (false, Some(handle))
    }

    pub fn cancel_turn(&self, cid: &str) -> bool {
        self.queues.lock().unwrap().remove(cid);
        let mut canceled_any = false;
        if let Some(t) = self.turns.lock().unwrap().get(cid).cloned() {
            let mut g = t.lock().unwrap();
            if !g.done {
                g.cancelled = true;
                g.cancel_notify.notify_waiters();
                canceled_any = true;
            }
        }
        // Reject pending approvals for this conversation
        let ids: Vec<String> = self
            .approvals
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, a)| a.conversation_id == cid)
            .map(|(k, _)| k.clone())
            .collect();
        for aid in ids {
            self.resolve_approval(&aid, false);
        }
        canceled_any
    }

    pub fn reset_conversation(&self, cid: &str) {
        self.cancel_turn(cid);
        self.invalidate_live_transcript(cid);
        self.conv_locks.lock().unwrap().remove(cid);
        if let Some(tid) = self.term_lru.lock().unwrap().remove(cid) {
            self.shell_pool.kill_term(&tid);
        }
    }

    async fn drive_conversation_turns(
        self: Arc<Self>,
        cid: String,
        mut current_turn: Arc<Mutex<LiveTurn>>,
    ) {
        loop {
            {
                let mut cnt = self.active_turns.lock().unwrap();
                *cnt += 1;
            }
            let (prompt, force_compact, gen) = {
                let g = current_turn.lock().unwrap();
                (g.prompt.clone(), g.force_compact, g.gen)
            };

            self.execute_single_turn(&cid, &current_turn, &prompt, force_compact, None, false, "", "")
                .await;

            {
                let mut cnt = self.active_turns.lock().unwrap();
                *cnt = cnt.saturating_sub(1);
            }
            self.touch_activity();

            // Check if next queued prompt waits
            let next_item = {
                let mut qs = self.queues.lock().unwrap();
                let item = qs.get_mut(&cid).and_then(|q| q.pop_front());
                if qs.get(&cid).map(|q| q.is_empty()).unwrap_or(false) {
                    qs.remove(&cid);
                }
                item
            };

            let Some((next_prompt, next_compact)) = next_item else {
                break;
            };
            if current_turn.lock().unwrap().cancelled {
                break;
            }
            let next_gen = {
                let mut gens = self.turn_gens.lock().unwrap();
                let n = gens.get(&cid).copied().unwrap_or(gen) + 1;
                gens.insert(cid.clone(), n);
                n
            };
            let new_turn = Arc::new(Mutex::new(LiveTurn::new(
                &cid,
                next_gen,
                &next_prompt,
                next_compact,
            )));
            self.turns.lock().unwrap().insert(cid.clone(), new_turn.clone());
            current_turn = new_turn;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_turn(
        self: &Arc<Self>,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        prompt: &str,
        force_compact: bool,
        model_override: Option<&str>,
        read_only: bool,
        subagent_role: &str,
        subagent_run_id: &str,
    ) {
        // v5.4.0: serialize per-conversation turn execution + post-turn push
        // bookkeeping so a fast follow-up turn never races with the previous
        // turn's `send_turn_push` updating `live_transcript` / KV cache.
        let _conv_lock = if subagent_run_id.is_empty() {
            Some(self.conv_lock(cid).lock_owned().await)
        } else {
            None
        };

        let Some(conv) = self.db.get_conversation(cid) else {
            let mut g = turn.lock().unwrap();
            g.emit("error", json!({"message": "Conversation not found"}));
            g.done = true;
            g.emit("turn_end", json!({"status": "error"}));
            return;
        };

        let workspace = conv["workspace"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(get_default_workspace);
        // Audit H1 fix (v5.1.1): the approval gate is derived from BOTH per-conversation
        // flags and is now actually enforced:
        //  - allow_all_tools = false (new default) -> "standard" mode: file-modifying
        //    tools and run_command/send_command_input require human approval.
        //  - review_file_edits = true (default) -> file-modifying tools ALWAYS require
        //    inline Allow/Deny review, even when auto-approve (yolo) is ON.
        //  - read-only subagent turns stay "yolo" (they cannot modify files anyway).
        // The effective mode is echoed to the UI via an "approval_mode" event so the
        // operator can always see whether the agent is running unattended.
        let allow_all = conv["allow_all_tools"].as_bool().unwrap_or(false);
        let review_edits = conv["review_file_edits"].as_bool().unwrap_or(true);
        let approval_mode = if read_only || allow_all {
            "yolo".to_string()
        } else {
            "standard".to_string()
        };
        // File-modifying tools require inline review whenever review_file_edits is on,
        // independent of the yolo/standard mode (matches the toggle's documented UI).
        let review_file_edits = !read_only && review_edits;
        {
            let mut g = turn.lock().unwrap();
            g.emit("approval_mode", json!({
                "mode": approval_mode,
                "allow_all_tools": allow_all,
                "review_file_edits": review_edits,
            }));
        }
        let selected_model = model_override
            .filter(|s| !s.is_empty())
            .or_else(|| conv["model"].as_str().filter(|s| !s.is_empty()))
            .unwrap_or("");
        let mut cfg = load_config_cached(&self.db);
        if !selected_model.is_empty() {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("model".to_string(), json!(selected_model));
            }
        }
        let mut upstream = get_provider_upstream(&cfg);

        let conn_type = upstream["type"].as_str().unwrap_or("openai").to_string();
        let active_model = upstream["model"].as_str().unwrap_or("default").to_string();
        let display_model = clean_model_display_name(&active_model);
        let provider_label = upstream["label"]
            .as_str()
            .unwrap_or("Local")
            .to_string();

        // Persist user message
        let mut user_msg_id = String::new();
        let mut auto_titled = false;
        // Track whether the conversation had a generic title before prompt auto-titling
        let initial_title = conv["title"].as_str().unwrap_or("").trim().to_string();
        let allow_ai_title = initial_title.is_empty()
            || initial_title == "New Chat"
            || initial_title.starts_with("Chat ");
        if !prompt.trim().is_empty() && subagent_run_id.is_empty() {
            if let Ok(um) = self.db.add_message(
                cid,
                "user",
                prompt,
                "",
                &json!([]),
                &json!({}),
                &json!([]),
                "done",
            ) {
                user_msg_id = um["id"].as_str().unwrap_or("").to_string();
            }
            // Auto-title generic conversations immediately on first prompt
            if allow_ai_title {
                let first_line = prompt.lines().next().unwrap_or(prompt).trim();
                let auto_title = clean_push_text(first_line, 56);
                if !auto_title.is_empty() {
                    let mut upd = serde_json::Map::new();
                    upd.insert("title".to_string(), json!(auto_title));
                    let _ = self.db.update_conversation_fields(cid, &upd);
                    auto_titled = true;
                    let mut g = turn.lock().unwrap();
                    g.emit("title", json!({"title": auto_title}));
                }
            }
            // v5.1.4: post-confirmation backup cleanup. A new user message is
            // explicit proof the user saw the previous turn's file changes and
            // moved on, so backup sets older than the 24h grace window can be
            // pruned. Never touches the current turn's sets (created after the
            // message timestamp) — those stay until the next confirmation.
            {
                let db = self.db.clone();
                tokio::task::spawn_blocking(move || {
                    let removed = backups::sweep_backups(&db);
                    if removed > 0 {
                        tracing::info!(removed, "pruned confirmed stale file backup sets");
                    }
                });
            }
        }
        let assistant_msg_id = self
            .db
            .add_message(
                cid,
                "assistant",
                "",
                "",
                &json!([]),
                &json!({"model": display_model, "provider": provider_label}),
                &json!([]),
                "streaming",
            )
            .ok()
            .and_then(|v| v["id"].as_str().map(str::to_string))
            .unwrap_or_default();

        {
            let mut g = turn.lock().unwrap();
            // v5.2.0: rehydrate the persisted task card. A plan with still-open
            // rows survives restarts, cancels, and steers — the user sees the
            // same checklist they had before. A fully-completed plan is NOT
            // rehydrated: a fresh task in the same conversation gets a fresh card.
            let persisted = self.db.plan_steps_get(cid);
            if !persisted.is_empty()
                && persisted.iter().any(|s| {
                    !crate::tools::is_complete_step_status(s["status"].as_str().unwrap_or(""))
                })
            {
                g.steps = persisted.clone();
                let steps_val = g.steps.clone();
                g.emit("steps", json!({"steps": steps_val}));
            }
            g.assistant_msg_id = assistant_msg_id.clone();
            g.model_label = display_model.clone();
            g.provider_label = provider_label.clone();
            g.emit(
                "start",
                json!({
                    "conversation_id": cid,
                    "user_message_id": user_msg_id,
                    "assistant_message_id": assistant_msg_id,
                    "model": display_model,
                    "provider": provider_label,
                    "prompt": prompt,
                }),
            );
        }

        // If connection type is Strata, ensure target model is loaded (handles WoL + swap + warmup)
        if conn_type == "strata" {
            // v5.1.3: never POST /v1/load while a background one-shot helper (sidebar
            // title / push summary) is in flight. A load can reset Strata's single
            // slot and evict the main conversation's KV prefix — the exact mechanism
            // behind "brand new 20-200 token chat right after I finish" dumping the
            // whole conversation out of engine memory. Wait briefly instead; if a
            // helper is still running, skip the probe (the model is evidently up —
            // the helper just talked to it) and let the turn proceed warm.
            let mut waited = 0;
            while self.helper_llm_inflight.load(Ordering::SeqCst) > 0 && waited < 40 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                waited += 1;
            }
            if self.helper_llm_inflight.load(Ordering::SeqCst) == 0 {
                let mut load_cfg = cfg.clone();
                if !selected_model.is_empty() && load_cfg.get("strata").and_then(|v| v.as_object()).is_some() {
                    load_cfg["strata"]["model"] = json!(selected_model);
                }
                {
                    let mut g = turn.lock().unwrap();
                    let phase = json!({"stage": "loading", "detail": format!("Loading {display_model} on Strata…")});
                    g.status_phase = Some(phase.clone());
                    g.emit("status", phase);
                }
                if let Err(e) = ensure_loaded(&self.http, &load_cfg).await {
                    let mut g = turn.lock().unwrap();
                    g.emit("status", json!({"stage": "warn", "detail": format!("Strata notice: {e}")}));
                } else {
                    upstream = get_provider_upstream(&load_cfg);
                }
            } else {
                tracing::info!("turn start: helper LLM call still in flight; skipping Strata load probe to protect KV slot");
            }
        }

        // Handle manual /compact compaction snapshot before turn if requested
        if force_compact {
            {
                let mut g = turn.lock().unwrap();
                g.emit("compaction", json!({"active": true, "mode": "manual", "detail": "Compacting conversation state…"}));
            }
            self.perform_compaction(cid, &upstream).await;
            {
                let mut g = turn.lock().unwrap();
                g.emit("compaction", json!({"active": false, "mode": "manual"}));
            }
        }

        // v5.1.0: proactive context management is driven solely by the UI-set
        // "Compaction Limit" (Settings -> LLM Connection ->
        // llm_connection.compaction_token_threshold). When the limit is reached a
        // single threshold compaction rewrites the prefix into a dense snapshot —
        // the only permitted context rewrite. All older-pruning paths are gone
        // (soft-limit tool-output pruning, leaked/length-retry pruning, and the
        // capped resume-history budget), because in-place rewrites of tool
        // outputs / assistant text / prior messages change the conversation
        // prefix and break upstream KV/prompt-cache reuse. The operator runs a
        // long context window on fast hardware and has opted out of pruning.
        let compaction_limit = cfg["agent"]["compaction_token_threshold"]
            .as_i64()
            .or_else(|| cfg["provider"]["compaction_token_threshold"].as_i64())
            .filter(|t| *t >= 4_000)
            .unwrap_or(96_000) as usize;

        // Build system prompt & prior conversation history
        // v5.3.3: the compaction protocol is part of the system prompt so every
        // request (and every post-compaction continuation) knows the preservation
        // contract: tool definitions and the pinned initial user request are
        // never compacted (mirrors the agy CLI's INITIAL_USER_REQUEST handling).
        let mut system_prompt = self.build_system_prompt(cid, &conv, &workspace, read_only, subagent_role);
        system_prompt.push_str("\n\n");
        system_prompt.push_str(COMPACTION_PROTOCOL);
        let selected_mcp_ids: Vec<String> = conv["mcp_servers"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let mcp_tools = discover_enabled_mcp_tools(
            &self.http,
            &self.db,
            &selected_mcp_ids,
        )
        .await;
        let mcp_map: HashMap<String, McpToolSpec> = mcp_tools
            .iter()
            .map(|t| (t.exposed_name.clone(), t.clone()))
            .collect();

        let allow_subagents =
            subagent_run_id.is_empty() && self.subagents_enabled() && self.native_subagents_enabled();
        let tool_schemas = builtin_tool_schemas(read_only, allow_subagents, &mcp_tools);

        // v5.4.0: WARM CONTINUATION FIRST — reuse the conversation's canonical
        // live OpenAI `messages` transcript (exact KV prefix from the previous
        // turn, including any mid-turn compaction or in-context push summary)
        // and simply append the new user prompt. Previously every turn threw
        // away the live transcript and rebuilt a flattened markdown
        // `<prior_conversation_history>` wrapper whose `(N message(s))` header
        // mutated on every turn — invalidating the upstream KV cache and
        // forcing a full cold prefill on every single follow-up message.
        //
        // Cold-start fallback (brand new conversation, legacy DB-only
        // conversation, post-`/compact`, post-regenerate, or subagent): build
        // from SQLite with the 75% cold-start cap and pinned root request.
        let warm_messages = if subagent_run_id.is_empty() {
            self.load_live_transcript(cid)
                .and_then(|prior| prepare_continuation_messages(&prior, &system_prompt, prompt))
        } else {
            None
        };

        let mut messages = if let Some(cont) = warm_messages {
            cont
        } else {
            let cold_start_cap = (compaction_limit / 4) * 3;
            let all_db_msgs = self.db.get_messages(cid);
            let root_msg_id = all_db_msgs
                .iter()
                .find(|m| m["role"].as_str() == Some("user"))
                .and_then(|m| m["id"].as_str().map(str::to_string));
            let mut exclude_ids: HashSet<String> = HashSet::from([assistant_msg_id.clone()]);
            // v5.4.0: also exclude the current turn's newly-persisted user
            // message so it is never duplicated inside <prior_conversation_history>
            // AND again as the trailing user prompt.
            if !user_msg_id.is_empty() {
                exclude_ids.insert(user_msg_id.clone());
            }
            if let Some(ref rid) = root_msg_id {
                exclude_ids.insert(rid.clone());
            }
            let history_ctx = build_resume_history_capped(
                &self.db,
                cid,
                &exclude_ids,
                usize::MAX,
                false,
                cold_start_cap,
            );

            let mut cold = vec![json!({"role": "system", "content": system_prompt})];
            let root_prompt_text = if let Some(ref rid) = root_msg_id {
                all_db_msgs
                    .iter()
                    .find(|m| m["id"].as_str() == Some(rid.as_str()))
                    .and_then(|m| m["content"].as_str().map(str::to_string))
                    .filter(|c| !c.trim().is_empty())
            } else {
                None
            };
            // Pin the root request verbatim when it is not the current prompt's
            // own DB message (on the very first turn the current prompt IS the
            // root request — pinning it twice would waste tokens and break the
            // Turn-1 KV prefix).
            let root_is_current = if !user_msg_id.is_empty() {
                root_msg_id.as_deref() == Some(user_msg_id.as_str())
            } else {
                root_prompt_text.as_deref() == Some(prompt)
            };
            if let Some(ref rt) = root_prompt_text {
                if !root_is_current {
                    cold.push(json!({
                        "role": "user",
                        "content": format!("{INITIAL_REQUEST_MARKER}\n{rt}\n</initial_user_request>")
                    }));
                }
            }
            if !history_ctx.0.is_empty() {
                cold.push(json!({"role": "user", "content": history_ctx.0}));
                cold.push(json!({"role": "assistant", "content": "Understood. I have reviewed the prior conversation context and will continue from here."}));
            }
            cold.push(json!({"role": "user", "content": prompt}));
            cold
        };

        let is_gemini = upstream["type"].as_str() == Some("gemini");
        let base_url = upstream["base_url"]
            .as_str()
            .unwrap_or("http://127.0.0.1:8080/v1")
            .trim_end_matches('/')
            .to_string();
        let api_key = upstream["api_key"].as_str().unwrap_or("none").to_string();
        let model_id = upstream["model"].as_str().unwrap_or("default").to_string();
        let allow_outside_reads = conv["allow_outside_reads"].as_bool().unwrap_or(false);

        let mut total_prompt_tokens = 0i64;
        let mut total_completion_tokens = 0i64;
        let mut last_prompt_tokens = 0i64;
        let mut final_status = "done".to_string();
        let mut loop_error = String::new();
        let mut leaked_retries = 0u8;
        let mut length_retries = 0u8;
        let mut ctx_recoveries = 0u8;
        let mut auto_compactions = 0u8;
        let mut bg_wait_retries = 0u8;
        let mut holistic_retries = 0u8;
        let mut dangling_retries = 0u8;
        let mut completed_naturally = false;
        let mut last_step_text = String::new();
        let mut steps_since_plan_update = 0u32;
        let mut active_bg_cmds: HashMap<String, String> = HashMap::new();
        let mut meta_ctx = StreamStepMetaCtx {
            enabled: subagent_run_id.is_empty(),
            allow_ai_title,
            meta_from_llm: false,
        };

        // v5.0.9: unlimited agent steps — turns now only end on natural completion,
        // cancellation, stream error, or user cancel. Every iteration below is a real
        // LLM step (no free spinning), and mid-turn context compaction plus cancellation
        // and interrupt checks keep long autonomous turns under control.
        let mut step_iter: u32 = 0;
        loop {
            step_iter += 1;
            {
                let g = turn.lock().unwrap();
                if g.cancelled || g.interrupted_for_queue {
                    final_status = if g.cancelled { "cancelled".to_string() } else { "done".to_string() };
                    // Cancelled/interrupted turns are terminal by design; the
                    // fallthrough guard below only applies to genuine completions.
                    break;
                }
            }

            // Threshold compaction only (v5.1.0): at the UI-set Compaction Limit a
            // single mid-turn compaction rewrites the prefix into a dense
            // snapshot. No tool-output / assistant-text pruning happens anywhere
            // below — the user keeps the full transcript verbatim so the LLM
            // engine's KV/prompt-cache prefix stays stable until this compaction.
            if (last_prompt_tokens as usize >= compaction_limit || estimate_messages_tokens(&messages) >= compaction_limit)
                && auto_compactions < 6
            {
                auto_compactions += 1;
                self.compact_turn_messages(cid, turn, &upstream, &mut messages).await;
            }

            // v5.2.1 hidden restart: when an earlier step's thinking stream was
            // detected looping, inject the recovery notice ONCE as a trailing
            // user message (the whole prefix stays byte-identical, so the KV
            // cache survives) and clear the detector window so a fresh loop in
            // a later step can still be caught.
            let notice_pending = { turn.lock().unwrap().loop_notice_pending };
            if notice_pending && !is_gemini {
                let mut g = turn.lock().unwrap();
                g.loop_notice_pending = false;
                g.loop_detector.reset();
                drop(g);
                tracing::info!(cid = cid, step = step_iter, "injecting LOOP-RECOVERY notice after detected thinking loop");
                messages.push(json!({"role": "user", "content": LOOP_RESTART_NOTICE}));
            }

            let step_out = if is_gemini {
                self.stream_gemini_step(
                    cid,
                    &model_id,
                    &api_key,
                    &messages,
                    &tool_schemas,
                    turn,
                    &mut meta_ctx,
                )
                .await
            } else {
                self.stream_openai_step(
                    cid,
                    &base_url,
                    &api_key,
                    &model_id,
                    &messages,
                    &tool_schemas,
                    turn,
                    &mut meta_ctx,
                )
                .await
            };

            let mut step = match step_out {
                Ok(s) => s,
                Err(e) => {
                    let low_e = e.to_ascii_lowercase();
                    let is_ctx_err = low_e.contains("context")
                        || low_e.contains("too long")
                        || low_e.contains("exceed")
                        || low_e.contains("n_ctx")
                        || low_e.contains("maximum");
                    if is_ctx_err && ctx_recoveries < 4 {
                        ctx_recoveries += 1;
                        // v5.1.0: emergency recovery after a genuine upstream
                        // context rejection. Full threshold compaction only — the
                        // user opted out of tool-output pruning; compaction
                        // collapses the history into a snapshot, which is enough
                        // to get back under the real limit.
                        self.compact_turn_messages(cid, turn, &upstream, &mut messages).await;
                        continue;
                    }
                    final_status = "error".to_string();
                    loop_error = e;
                    completed_naturally = true;
                    break;
                }
            };

            total_prompt_tokens += step.prompt_tokens;
            total_completion_tokens += step.completion_tokens;
            if step.prompt_tokens > 0 {
                last_prompt_tokens = step.prompt_tokens;
            }
            if step.prompt_tokens > 0 || step.completion_tokens > 0 {
                let mut cu = serde_json::Map::new();
                cu.insert("context_used".to_string(), json!(step.prompt_tokens + step.completion_tokens));
                let _ = self.db.update_conversation_fields(cid, &cu);
                let mut g = turn.lock().unwrap();
                g.emit(
                    "usage",
                    json!({
                        "prompt_tokens": step.prompt_tokens,
                        "completion_tokens": step.completion_tokens,
                        "total_tokens": step.prompt_tokens + step.completion_tokens,
                    }),
                );
            }

            // Recover complete leaked <tool_call> blocks directly (e.g. when llama.cpp's XML parser
            // chokes on large multi-edit JSON arrays), then retry any truly truncated/unclosed calls.
            if step.tool_calls.is_empty() && !step.text.is_empty() {
                let (cleaned_text, recovered_calls) = extract_leaked_tool_calls(&step.text);
                if !recovered_calls.is_empty() {
                    tracing::info!(
                        "Recovered {} leaked XML/JSON tool_call(s) directly on cid={}",
                        recovered_calls.len(),
                        cid
                    );
                    step.text = cleaned_text;
                    step.tool_calls = recovered_calls;
                    let mut g = turn.lock().unwrap();
                    strip_leaked_tool_call_from_turn(&mut g);
                    let synced = g.content.clone();
                    g.emit("content_sync", json!({"content": synced}));
                }
            } else if !step.text.is_empty() {
                // v5.0.8: even when nothing was recovered (tool_calls already present via
                // native path, or extract found no parsable block), scrub any COMPLETE
                // leaked blocks still sitting in accumulated content so the UI never shows
                // a false "Truncated / unparsed tool call" warning for well-formed XML.
                let leaked_blocks_present = {
                    let low = step.text.to_ascii_lowercase();
                    low.contains("<tool_call>") && low.contains("</tool_call>")
                };
                if leaked_blocks_present {
                    let mut g = turn.lock().unwrap();
                    strip_complete_leaked_calls_from_turn(&mut g);
                    let synced = g.content.clone();
                    g.emit("content_sync", json!({"content": synced}));
                }
            }

            if step.tool_calls.is_empty() {
                if let Some(leaked) = detect_leaked_tool_call(&step.text) {
                    if leaked_retries < 3 {
                        leaked_retries += 1;
                        {
                            let mut g = turn.lock().unwrap();
                            strip_leaked_tool_call_from_turn(&mut g);
                            let synced = g.content.clone();
                            g.emit("content_sync", json!({"content": synced}));
                        }
                        messages.push(json!({"role": "assistant", "content": step.text}));
                        messages.push(json!({
                            "role": "user",
                            "content": format!("System notice: Your tool call for `{leaked}` was truncated mid-stream or unclosed. Split large changes into smaller separate `{leaked}` calls (1-2 small Target/Replacement chunks per call) and re-issue natively.")
                        }));
                        continue;
                    }
                }
                if matches!(step.finish_reason.as_str(), "length" | "truncated") && length_retries < 2 {
                    length_retries += 1;
                    messages.push(json!({"role": "assistant", "content": step.text}));
                    messages.push(json!({
                        "role": "user",
                        "content": "System notice: Your previous generation was cut short mid-response (`finish_reason=length`/stream truncation). Continue directly from where you stopped and finish any pending edits cleanly without repeating earlier text."
                    }));
                    continue;
                }

                // Prune already-finished background commands first and wait/resume if any started
                // in this turn are still running (e.g. long cargo test / build processes).
                active_bg_cmds.retain(|id, _| {
                    !self
                        .shell_pool
                        .bg_status_snapshot(id)
                        .map(|(done, _, _)| done)
                        .unwrap_or(true)
                });
                if !active_bg_cmds.is_empty() && bg_wait_retries < 16 {
                    bg_wait_retries += 1;
                    let summary_list: Vec<String> = active_bg_cmds
                        .values()
                        .map(|c| truncate_chars(c, 48))
                        .collect();
                    {
                        let mut g = turn.lock().unwrap();
                        let detail = format!("Waiting for running command: {}…", summary_list.join(", "));
                        let phase = json!({"stage": "waiting_command", "detail": detail});
                        g.status_phase = Some(phase.clone());
                        g.emit("status", phase);
                    }
                    let cancel_notify = turn.lock().unwrap().cancel_notify.clone();
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
                    let mut cancelled_wait = false;
                    loop {
                        let any_done = active_bg_cmds.keys().any(|id| {
                            self.shell_pool
                                .bg_status_snapshot(id)
                                .map(|(done, _, _)| done)
                                .unwrap_or(true)
                        });
                        if any_done || tokio::time::Instant::now() >= deadline {
                            break;
                        }
                        tokio::select! {
                            _ = cancel_notify.notified() => {
                                cancelled_wait = true;
                                break;
                            }
                            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                        }
                    }
                    if cancelled_wait {
                        for id in active_bg_cmds.keys() {
                            self.shell_pool.terminate_bg(id);
                        }
                        final_status = "cancelled".to_string();
                        completed_naturally = true;
                        break;
                    }
                    let mut updates = Vec::new();
                    let mut finished_ids = Vec::new();
                    for (id, cmd) in &active_bg_cmds {
                        if let Some((done, code, out)) = self.shell_pool.bg_status_snapshot(id) {
                            let st = if done {
                                finished_ids.push(id.clone());
                                format!("finished (ExitCode: {})", code.unwrap_or(-1))
                            } else {
                                "still running".to_string()
                            };
                            updates.push(format!(
                                "Command `{}` ({}) — {}:\n{}",
                                truncate_chars(cmd, 80),
                                id,
                                st,
                                if out.is_empty() { "(no output yet)".to_string() } else { out }
                            ));
                        } else {
                            finished_ids.push(id.clone());
                        }
                    }
                    for id in finished_ids {
                        active_bg_cmds.remove(&id);
                    }
                    if !updates.is_empty() {
                        messages.push(json!({"role": "assistant", "content": step.text}));
                        messages.push(json!({
                            "role": "user",
                            "content": format!(
                                "System notice: Do NOT end this conversation while commands/tasks are still pending. Here is the updated status of your background command(s):\n\n{}\n\nInspect the results, wait with `command_status` if anything is still running, fix any failures, and complete the entire task wholistically.",
                                updates.join("\n\n")
                            )
                        }));
                        continue;
                    }
                }

                // Prevent premature turn termination if the plan still has active/pending steps
                if holistic_retries < 4 {
                    let incomplete_titles: Vec<String> = {
                        let g = turn.lock().unwrap();
                        g.steps
                            .iter()
                            .filter(|s| matches!(s["status"].as_str(), Some("in_progress" | "pending")))
                            .filter_map(|s| s["title"].as_str().map(str::to_string))
                            .collect()
                    };
                    if !incomplete_titles.is_empty() {
                        holistic_retries += 1;
                        messages.push(json!({"role": "assistant", "content": step.text}));
                        messages.push(json!({
                            "role": "user",
                            "content": format!(
                                "System notice: You attempted to conclude while plan steps remain incomplete ({}). Complete and verify every remaining step wholistically, and mark steps `done` via `update_steps` before giving your final response.",
                                incomplete_titles.join(", ")
                            )
                        }));
                        continue;
                    }
                }
                // Prevent stopping mid-intent when the reply ends cleanly with a deferred tool lead-in (e.g. "Let me check:")
                let trimmed_text = step.text.trim_end();
                if dangling_retries < 2
                    && step_iter > 1 // preserves pre-v5.0.9 `for _step_iter in 0..240` semantics: skip on the first iteration only
                    && trimmed_text.ends_with(':')
                    && !trimmed_text.ends_with("```")
                {
                    dangling_retries += 1;
                    messages.push(json!({"role": "assistant", "content": step.text}));
                    messages.push(json!({
                        "role": "user",
                        "content": "System notice: Your message stopped after introducing a next step (`...:` ) without invoking a tool call. Execute the next tool call now and continue until the entire task is completed."
                    }));
                    continue;
                }
                completed_naturally = true;
                last_step_text = step.text.clone();
                break;
            }

            // Append assistant message with tool_calls
            messages.push(json!({
                "role": "assistant",
                "content": if step.text.is_empty() { Value::Null } else { json!(step.text) },
                "tool_calls": step.tool_calls,
            }));

            let mut step_called_update_steps = false;
            for tc in &step.tool_calls {
                let tc_id = tc["id"].as_str().unwrap_or("call_1").to_string();
                let fn_name = tc["function"]["name"].as_str().unwrap_or("tool").to_string();
                let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let parsed_args = if args_str.trim().is_empty() {
                    Ok(json!({}))
                } else {
                    serde_json::from_str::<Value>(args_str)
                };
                let (args_val, parse_err) = match parsed_args {
                    Ok(v) => (v, None),
                    Err(e) => (
                        json!({"_raw_truncated_arguments": truncate_chars(args_str, 400)}),
                        Some(format!("Error: truncated or invalid JSON arguments for `{fn_name}` ({e}). Retry `{fn_name}` with valid JSON (for large `edit_file` edits, use smaller chunks).")),
                    ),
                };

                let tool_entry_idx = {
                    let mut g = turn.lock().unwrap();
                    g.running_tools += 1;
                    g.tools.push(json!({
                        "id": tc_id,
                        "name": fn_name,
                        "args": args_val,
                        "status": "running",
                        "result": "",
                        "error": "",
                    }));
                    let idx = g.tools.len() - 1;
                    let ev_entry = g.tools[idx].clone();
                    g.emit("tool_call", ev_entry);
                    idx
                };

                let approved = if parse_err.is_some() {
                    false
                } else if (review_file_edits && is_file_modify_tool(&fn_name))
                    || needs_approval(&approval_mode, &fn_name)
                {
                    let diff = compute_approval_diff(&fn_name, &args_val, &workspace);
                    self.request_approval(cid, turn, &fn_name, &args_val, &diff).await
                } else {
                    true
                };

                let mut tool_err = String::new();
                let tool_result = if let Some(perr) = parse_err {
                    tool_err = perr.clone();
                    perr
                } else if !approved {
                    tool_err = "Tool execution denied by user.".to_string();
                    "Denied by user.".to_string()
                } else {
                    // Snapshot pre-edit state on first modify of path
                    if is_file_modify_tool(&fn_name) {
                        if let Some(target_path) = extract_file_path_from_args(&args_val, &workspace) {
                            let key = target_path.display().to_string();
                            let mut g = turn.lock().unwrap();
                            if !g.file_snapshots.contains_key(&key) {
                                let snap = read_text_snapshot(&target_path, 512_000);
                                g.file_snapshots.insert(key.clone(), snap);
                                g.edited_file_order.push(key);
                            }
                        }
                    }

                    // v5.1.4: backup-before-write. For destructive ops, mirror the
                    // pre-write bytes into the turn's backup set BEFORE the tool
                    // runs (the snapshot above is the same pre-state, reused here).
                    // Backup failure never blocks the edit — it only skips the undo copy.
                    let backup_set_dir = if is_file_modify_tool(&fn_name) {
                        file_modify_op(&fn_name, &args_val).and_then(|op| {
                            let target_path = extract_file_path_from_args(&args_val, &workspace)?;
                            let pre = read_text_snapshot(&target_path, 32 * 1024 * 1024);
                            let (turn_id, db) = {
                                let g = turn.lock().unwrap();
                                (g.turn_id.clone(), self.db.clone())
                            };
                            // Subagent child conversations never receive user
                            // messages, so link their backup sets to the parent
                            // conversation for post-confirmation pruning.
                            let parent_cid = if subagent_run_id.is_empty() {
                                None
                            } else {
                                self.db
                                    .subagent_run_get(subagent_run_id)
                                    .and_then(|r| r["parent_conversation_id"].as_str().map(str::to_string))
                            };
                            let set_dir = backups::record_backup(
                                &db,
                                cid,
                                &turn_id,
                                op,
                                &target_path,
                                pre.as_deref(),
                                parent_cid.as_deref(),
                            )?;
                            let mut g = turn.lock().unwrap();
                            let dir_s = set_dir.display().to_string();
                            if !g.backup_sets.contains(&dir_s) {
                                g.backup_sets.push(dir_s.clone());
                            }
                            Some(dir_s)
                        })
                    } else {
                        None
                    };
                    if backup_set_dir.is_some() {
                        tracing::info!(cid, tool = %fn_name, "file backup recorded before write");
                    }

                    if fn_name.eq_ignore_ascii_case("update_steps") {
                        step_called_update_steps = true;
                        steps_since_plan_update = 0;
                        // v5.3.0 / v5.4.1: index-based CRUD with real 1-based
                        // auto-start notice and echoed authoritative plan state
                        // so the model always has the current 1-based indexes.
                        let ops = crate::tools::parse_step_operations(&args_val);
                        let mut g = turn.lock().unwrap();
                        let (merged, note) = crate::tools::apply_step_operations(&g.steps, &ops);
                        let (merged, auto_started) = crate::tools::auto_start_next_pending_step(&merged);
                        g.steps = merged.clone();
                        g.emit("steps", json!({"steps": merged}));
                        let _ = self.db.plan_steps_set(cid, &merged);
                        let auto_note = auto_started
                            .map(|(idx, t)| format!(" Auto-started step {idx} as in_progress: {t}."))
                            .unwrap_or_default();
                        let header = match note {
                            Some(n) => format!("Steps updated and persisted ({} steps in plan). {n}{auto_note}", merged.len()),
                            None => format!("Steps updated and persisted ({} steps in plan).{auto_note}", merged.len()),
                        };
                        if merged.is_empty() {
                            header
                        } else {
                            format!("{header}\n\n{}", crate::tools::format_plan_status(&merged))
                        }
                    } else if fn_name.eq_ignore_ascii_case("get_steps") {
                        // v5.2.0: authoritative plan state straight from the DB.
                        // Prefer the in-memory card when it is ahead of the DB
                        // (same process, just written); otherwise read the DB.
                        let mem = { turn.lock().unwrap().steps.clone() };
                        let db_rows = self.db.plan_steps_get(cid);
                        let steps = if mem.is_empty() { db_rows } else { mem };
                        crate::tools::format_plan_status(&steps)
                    } else if fn_name.eq_ignore_ascii_case("invoke_subagent") && allow_subagents {
                        let sub_prompt = args_val["Prompt"]
                            .as_str()
                            .or_else(|| args_val["prompt"].as_str())
                            .unwrap_or("")
                            .to_string();
                        let sub_role = args_val["Role"]
                            .as_str()
                            .or_else(|| args_val["role"].as_str())
                            .unwrap_or("Researcher")
                            .to_string();
                        let sub_model = args_val["Model"].as_str().unwrap_or("").to_string();
                        let sub_ws = args_val["Workspace"]
                            .as_str()
                            .unwrap_or(&workspace)
                            .to_string();
                        let sub_ro = args_val["ReadOnly"].as_bool().unwrap_or(false);
                        match self.launch_subagent(
                            cid,
                            &sub_prompt,
                            &sub_role,
                            "",
                            &sub_role,
                            &sub_model,
                            &sub_ws,
                            sub_ro,
                        ) {
                            Ok(run) => {
                                let rid = run["id"].as_str().unwrap_or("").to_string();
                                loop {
                                    if turn.lock().unwrap().cancelled {
                                        self.cancel_subagent(&rid);
                                        tool_err = "Cancelled".to_string();
                                        break "Subagent cancelled.".to_string();
                                    }
                                    if let Some(cur) = self.db.subagent_run_get(&rid) {
                                        match cur["status"].as_str().unwrap_or("") {
                                            "done" => break cur["result"].as_str().unwrap_or("").to_string(),
                                            "error" | "cancelled" => {
                                                tool_err = cur["error"].as_str().unwrap_or("Subagent failed").to_string();
                                                break tool_err.clone();
                                            }
                                            _ => {}
                                        }
                                    }
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                }
                            }
                            Err(e) => {
                                tool_err = e.clone();
                                format!("Subagent error: {e}")
                            }
                        }
                    } else if let Some(mcp_spec) = mcp_map.get(&fn_name) {
                        call_mcp_tool(&self.http, mcp_spec, args_val.clone()).await
                    } else {
                        let def_tid = self.term_lru.lock().unwrap().get(cid).cloned();
                        let ws_clone = workspace.clone();
                        let pool = self.shell_pool.clone();
                        let fn_clone = fn_name.clone();
                        let args_clone = args_val.clone();
                        let db_dir_clone = self.db.db_dir().to_path_buf();
                        let (out, used_tid) = tokio::task::spawn_blocking(move || {
                            execute_sync_fs_tool(
                                &fn_clone,
                                &args_clone,
                                &ws_clone,
                                allow_outside_reads,
                                read_only,
                                &pool,
                                def_tid.as_deref(),
                                Some(&db_dir_clone),
                            )
                        })
                        .await
                        .unwrap_or_else(|e| (format!("Tool panicked: {e}"), None));

                        if let Some(tid) = used_tid {
                            self.term_lru.lock().unwrap().insert(cid.to_string(), tid);
                        }
                        if fn_name.eq_ignore_ascii_case("run_command") {
                            if let Some(id_rest) = out.strip_prefix("Command still running in background (CommandId: ") {
                                if let Some(end_paren) = id_rest.find(')') {
                                    let bg_id = id_rest[..end_paren].trim().to_string();
                                    let cmd_str = args_val["CommandLine"]
                                        .as_str()
                                        .or_else(|| args_val["command"].as_str())
                                        .unwrap_or("")
                                        .trim();
                                    let is_explicit_daemon = cmd_str.ends_with('&')
                                        || cmd_str.contains("nohup ")
                                        || cmd_str.contains("setsid ");
                                    if !bg_id.is_empty() && !is_explicit_daemon {
                                        active_bg_cmds.insert(bg_id, cmd_str.to_string());
                                    }
                                }
                            }
                        } else if matches!(
                            fn_name.to_ascii_lowercase().as_str(),
                            "command_status" | "send_command_input"
                        ) {
                            if let Some(cmd_id) = args_val["CommandId"]
                                .as_str()
                                .or_else(|| args_val["command_id"].as_str())
                                .map(str::trim)
                            {
                                let terminated = fn_name.eq_ignore_ascii_case("send_command_input")
                                    && args_val["Terminate"].as_bool().unwrap_or(false);
                                if terminated
                                    || self
                                        .shell_pool
                                        .bg_status_snapshot(cmd_id)
                                        .map(|(done, _, _)| done)
                                        .unwrap_or(true)
                                {
                                    active_bg_cmds.remove(cmd_id);
                                }
                            }
                        }
                        if out.starts_with("Error:") {
                            tool_err = out.clone();
                        }
                        out
                    }
                };

                {
                    let mut g = turn.lock().unwrap();
                    g.running_tools = g.running_tools.saturating_sub(1);
                    let entry = json!({
                        "id": tc_id,
                        "name": fn_name,
                        "args": args_val,
                        "status": if tool_err.is_empty() { "done" } else { "error" },
                        "result": tool_result,
                        "error": truncate_chars(&tool_err, 4_000),
                    });
                    if tool_entry_idx < g.tools.len() {
                        g.tools[tool_entry_idx] = entry.clone();
                    }
                    g.emit("tool_result", entry);

                    if is_file_modify_tool(&fn_name) && !g.edited_file_order.is_empty() {
                        let mut fc = Vec::new();
                        for p_str in g.edited_file_order.clone() {
                            let before = g.file_snapshots.get(&p_str).cloned().flatten();
                            let after = read_text_snapshot(Path::new(&p_str), 512_000);
                            if let Some(d) = build_file_diff_entry(
                                Path::new(&p_str),
                                &workspace,
                                before.as_deref(),
                                after.as_deref(),
                            ) {
                                fc.push(d);
                            }
                        }
                        g.file_changes = fc.clone();
                        let ta: i64 = fc.iter().filter_map(|f| f["added"].as_i64()).sum();
                        let tr: i64 = fc.iter().filter_map(|f| f["removed"].as_i64()).sum();
                        g.emit("file_changes", json!({"files": fc, "total_added": ta, "total_removed": tr, "prompt": truncate_chars(prompt, 140)}));
                    }

                    if g.interrupt_for_queue && !g.interrupted_for_queue {
                        g.interrupted_for_queue = true;
                        g.cancel_notify.notify_waiters();
                    }
                    let mid = g.assistant_msg_id.clone();
                    let snap_c = g.content.clone();
                    let snap_t = g.thinking.clone();
                    let snap_tools = g.tools.clone();
                    let snap_segs = g.build_live_segments();
                    drop(g);
                    if !mid.is_empty() {
                        let _ = self.db.update_message(
                            &mid,
                            Some(&snap_c),
                            Some(&snap_t),
                            Some(&json!(snap_tools)),
                            None,
                            Some(&json!(snap_segs)),
                            Some("streaming"),
                        );
                    }
                }

                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tc_id,
                    "content": tool_result,
                }));
            }

            // v5.4.1: mid-turn plan-sync drift guard. If the conversation has
            // an active plan with open steps and 3+ tool-calling steps elapse
            // without an `update_steps` call, append a concise 1-line reminder
            // to the tail tool result (100% KV-cache safe — never mutates prior
            // messages) so the model updates the live card promptly instead of
            // jumping around and batching updates at the very end.
            if !step_called_update_steps {
                let current_steps = { turn.lock().unwrap().steps.clone() };
                let has_open = current_steps.iter().any(|s| {
                    matches!(s["status"].as_str(), Some("in_progress" | "pending"))
                });
                if has_open {
                    steps_since_plan_update += 1;
                    if let Some(reminder) =
                        crate::tools::format_plan_sync_reminder(&current_steps, steps_since_plan_update)
                    {
                        if let Some(last_msg) = messages.last_mut() {
                            if last_msg["role"].as_str() == Some("tool") {
                                let existing = last_msg["content"].as_str().unwrap_or("");
                                last_msg["content"] = json!(format!("{existing}\n\n{reminder}"));
                                steps_since_plan_update = 0;
                            }
                        }
                    }
                }
            }
        }

        // Unlimited loop (v5.0.9): no step-iteration cap exists, so falling through
        // here with status still "done" means a cancellation raced without setting
        // `g.cancelled`. Report that defensively instead of a fake success.
        if !completed_naturally && final_status == "done" {
            final_status = "error".to_string();
            loop_error = "Agent loop ended unexpectedly without completing the task.".to_string();
        }

        // Persist finalized assistant message & segments
        let (final_content, final_thinking, final_tools, final_steps, final_changes) = {
            let mut g = turn.lock().unwrap();
            let fin_steps = finalize_steps(&g.steps, &final_status);
            if !fin_steps.is_empty() {
                g.steps = fin_steps.clone();
                g.emit("steps", json!({"steps": fin_steps}));
                // v5.2.0: persist the settled card too (turn ended; the stored
                // snapshot is the conversation's final plan state).
                let _ = self.db.plan_steps_set(cid, &fin_steps);
            }
            if !loop_error.is_empty() && g.content.is_empty() {
                g.content = format!("Error: {loop_error}");
            }
            // v5.3.8: last-resort scrub — if a leaked [[CHAT_TITLE:/[[CHAT_META:
            // tag somehow survived streaming (double-emitted header, parser
            // disabled after the first step, non-streamed step), strip it here so
            // it never reaches the persisted bubble, sidebar, or push summary.
            if !g.content.is_empty() {
                let low = g.content.to_ascii_lowercase();
                if low.contains("[[chat_title") || low.contains("[[chat_meta") {
                    let cleaned = strip_chat_meta_tags(&g.content);
                    if cleaned != g.content {
                        tracing::info!("stripped leaked CHAT_TITLE/CHAT_META tag from final content");
                        g.content = cleaned;
                        let synced = g.content.clone();
                        g.emit("content_sync", json!({"content": synced}));
                    }
                }
            }
            let fc_seg = if !g.file_changes.is_empty() {
                Some(json!({
                    "type": "file_changes",
                    "files": g.file_changes,
                    "total_added": g.file_changes.iter().filter_map(|f| f["added"].as_i64()).sum::<i64>(),
                    "total_removed": g.file_changes.iter().filter_map(|f| f["removed"].as_i64()).sum::<i64>(),
                    "prompt": truncate_chars(prompt, 140),
                }))
            } else {
                None
            };
            let mut segments = Vec::new();
            if !g.thinking.is_empty() {
                segments.push(json!({"type": "thinking", "text": g.thinking}));
            }
            if !g.tools.is_empty() {
                segments.push(json!({"type": "tools", "items": g.tools}));
            }
            if !fin_steps.is_empty() {
                segments.push(json!({"type": "steps", "steps": fin_steps}));
            }
            if let Some(fc) = fc_seg {
                segments.push(fc);
            }
            if !g.content.is_empty() {
                segments.push(json!({"type": "text", "text": g.content}));
            }
            (
                g.content.clone(),
                g.thinking.clone(),
                g.tools.clone(),
                segments,
                g.file_changes.clone(),
            )
        };

        let _ = self.db.update_message(
            &assistant_msg_id,
            Some(&final_content),
            Some(&final_thinking),
            Some(&json!(final_tools)),
            Some(&json!({
                "prompt_tokens": total_prompt_tokens,
                "completion_tokens": total_completion_tokens,
                "total_tokens": total_prompt_tokens + total_completion_tokens,
            })),
            Some(&json!(final_steps)),
            Some(&final_status),
        );

        let _ = final_changes;

        // v5.4.0: finalize and persist the canonical live transcript BEFORE
        // emitting `done` so Turn N+1 (and post-turn push bookkeeping) see the
        // exact complete message sequence including the final assistant reply.
        if subagent_run_id.is_empty() && final_status == "done" {
            let reply_for_transcript = {
                let raw = if !last_step_text.trim().is_empty() {
                    last_step_text.as_str()
                } else {
                    final_content.as_str()
                };
                let low = raw.to_ascii_lowercase();
                if low.contains("[[chat_title") || low.contains("[[chat_meta") {
                    strip_chat_meta_tags(raw)
                } else {
                    raw.to_string()
                }
            };
            let trimmed_reply = reply_for_transcript.trim();
            if !trimmed_reply.is_empty() {
                let last_is_same = messages
                    .last()
                    .filter(|m| m["role"].as_str() == Some("assistant") && m.get("tool_calls").is_none())
                    .and_then(|m| m["content"].as_str())
                    .map(|c| c.trim() == trimmed_reply)
                    .unwrap_or(false);
                if !last_is_same {
                    messages.push(json!({"role": "assistant", "content": reply_for_transcript}));
                }
            }
            self.save_live_transcript(cid, &messages);
        }

        let interrupted_for_queue = {
            let mut g = turn.lock().unwrap();
            g.done = true;
            let stop_reason = if g.interrupted_for_queue { "steered" } else { "end_turn" };
            match final_status.as_str() {
                "error" => g.emit(
                    "error",
                    json!({
                        "status": "error",
                        "message": if loop_error.is_empty() { "Unknown error" } else { &loop_error },
                        "assistant_msg_id": assistant_msg_id,
                    }),
                ),
                "cancelled" => g.emit(
                    "cancelled",
                    json!({
                        "status": "cancelled",
                        "assistant_msg_id": assistant_msg_id,
                    }),
                ),
                _ => g.emit(
                    "done",
                    json!({
                        "status": "done",
                        "assistant_msg_id": assistant_msg_id,
                        "stop_reason": stop_reason,
                    }),
                ),
            }
            g.interrupted_for_queue
        };

        // Background post-turn tasks: refine sidebar summary if LLM didn't stream one + web push
        if subagent_run_id.is_empty() && final_status == "done" && !final_content.is_empty() {
            if !meta_ctx.meta_from_llm && !auto_titled {
                self.schedule_conversation_summary(cid);
            }
            // v5.4.0: skip push summary when the user already steered/queued a
            // follow-up prompt (they are actively in the chat), and pass the
            // exact `tool_schemas` used by `stream_openai_step` so the push
            // bookkeeping request has a 100% byte-identical KV prefix.
            if !interrupted_for_queue && !self.has_queued_prompt(cid) {
                self.send_turn_push(cid, &final_content, &upstream, &messages, &tool_schemas)
                    .await;
            }
        }
    }

    /// Push a streamed thought delta into the live turn: accumulate, emit the
    /// SSE delta, and run the v5.2.1 anti-loop detector on the rolling window.
    /// On a confident repetition hit, emits `loop_detected` ONCE per attempt and
    /// arms `loop_notice_pending` so the next LLM request carries the hidden
    /// LOOP-RECOVERY notice (the "hidden restart").
    fn push_thought_delta(&self, cid: &str, turn: &Arc<Mutex<LiveTurn>>, rc: &str, reported: &mut bool) {
        if rc.is_empty() {
            return;
        }
        let mut g = turn.lock().unwrap();
        g.thinking.push_str(rc);
        g.emit("thought", json!({"delta": rc}));
        g.loop_detector.feed(rc);
        if !*reported {
            if let Some(info) = g.loop_detector.scan() {
                *reported = true;
                g.loop_notice_pending = true;
                tracing::warn!(
                    cid = cid,
                    cycle = info.cycle,
                    repeats = info.repeats,
                    confidence = info.confidence,
                    "thinking loop detected — emitting loop_detected + arming restart notice"
                );
                g.emit(
                    "loop_detected",
                    json!({
                        "active": true,
                        "cycle": info.cycle,
                        "repeats": info.repeats,
                        "confidence": info.confidence,
                        "sample": info.sample,
                        "detail": "Thinking output is repeating itself — recovery notice queued for the next step.",
                    }),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_openai_step(
        &self,
        cid: &str,
        base_url: &str,
        api_key: &str,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        turn: &Arc<Mutex<LiveTurn>>,
        meta_ctx: &mut StreamStepMetaCtx,
    ) -> Result<StepOutcome, String> {
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let mut body = json!({
            "model": model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }

        let mut req = self.http.post(&url).json(&body);
        if !api_key.is_empty() && api_key != "none" {
            req = req.bearer_auth(api_key);
        }

        let resp = req.send().await.map_err(|e| format!("LLM request failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
            return Err(format!("LLM HTTP {status}: {}", truncate_chars(&err_txt, 500)));
        }

        let cancel_notify = turn.lock().unwrap().cancel_notify.clone();
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut text = String::new();
        let mut prompt_tokens = 0i64;
        let mut completion_tokens = 0i64;
        let mut finish_reason = String::new();
        let mut saw_done = false;
        let mut received_any = false;
        let mut tool_acc: HashMap<usize, (String, String, String)> = HashMap::new();
        // v5.3.8: ALWAYS run the prefix filter when meta is enabled — the parser
        // both extracts the title AND hides the tag. Disabling it after the first
        // parse (old `!meta_from_llm` gate) let a second [[CHAT_TITLE:...]] header
        // in a later step stream through raw into the bubble. Title application
        // is gated separately below.
        let mut meta_parser = StreamMetaParser::new(meta_ctx.enabled);
        // v5.2.1: per-step anti-loop reporting flag (one banner per streaming step).
        let mut loop_reported = false;

        loop {
            let idle_dur = if received_any {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(600)
            };
            let chunk = tokio::select! {
                _ = cancel_notify.notified() => {
                    let rem = meta_parser.finish();
                    if !rem.is_empty() {
                        text.push_str(&rem);
                        let mut g = turn.lock().unwrap();
                        g.content.push_str(&rem);
                        g.emit("text", json!({"delta": rem}));
                    }
                    return Ok(StepOutcome { text, tool_calls: Vec::new(), prompt_tokens, completion_tokens, finish_reason: "cancelled".to_string() });
                }
                res = tokio::time::timeout(idle_dur, stream.next()) => match res {
                    Ok(c) => c,
                    Err(_) => {
                        return Err(format!("Stream idle timeout after {}s", idle_dur.as_secs()));
                    }
                },
            };
            let Some(item) = chunk else {
                if !buf.trim().is_empty() {
                    buf.push('\n');
                }
                break;
            };
            received_any = true;
            let bytes = item.map_err(|e| format!("Stream read error: {e}"))?;
            buf.push_str(&String::from_utf8_lossy(&bytes));

            // v5.3.5: consume lines via an offset and drain ONCE per chunk — the
            // old per-newline buf.drain(..=nl) shifted the whole buffer per line
            // (O(n^2) on long streamed steps).
            let mut consumed = 0usize;
            while let Some(nl) = buf[consumed..].find('\n').map(|i| i + consumed) {
                let line = buf[consumed..nl].trim().to_string();
                consumed = nl + 1;
                if !line.starts_with("data:") {
                    continue;
                }
                let payload = line[5..].trim();
                if payload == "[DONE]" {
                    saw_done = true;
                    // v5.3.5: consume this line before breaking so the offset
                    // drain below does not re-read it as a trailing data line.
                    consumed = nl + 1;
                    break;
                }
                let parsed = serde_json::from_str::<Value>(payload);
                let Ok(v) = parsed else {
                    continue;
                };
                if let Some(usage) = v.get("usage") {
                    prompt_tokens = usage["prompt_tokens"].as_i64().unwrap_or(prompt_tokens);
                    completion_tokens = usage["completion_tokens"].as_i64().unwrap_or(completion_tokens);
                }
                let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
                    continue;
                };
                if let Some(fr) = choice.get("finish_reason").and_then(|x| x.as_str()) {
                    if !fr.is_empty() {
                        finish_reason = fr.to_string();
                    }
                }
                let delta = &choice["delta"];
                if let Some(rc) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(|x| x.as_str())
                {
                    if !rc.is_empty() {
                        self.push_thought_delta(cid, turn, rc, &mut loop_reported);
                    }
                }
                if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                    if !c.is_empty() {
                        let (parsed_meta, visible) = meta_parser.push(c);
                        if let Some((m_title, _)) = parsed_meta {
                            if !m_title.is_empty()
                                && meta_ctx.allow_ai_title
                                && !meta_ctx.meta_from_llm
                            {
                                self.apply_live_chat_meta(cid, turn, &m_title, "");
                                meta_ctx.meta_from_llm = true;
                            }
                        }
                        if !visible.is_empty() {
                            text.push_str(&visible);
                            let mut g = turn.lock().unwrap();
                            g.content.push_str(&visible);
                            g.emit("text", json!({"delta": visible}));
                        }
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
                    for tc in tcs {
                        let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                        let entry = tool_acc.entry(idx).or_insert_with(|| {
                            (
                                format!("call_{}", idx + 1),
                                String::new(),
                                String::new(),
                            )
                        });
                        if let Some(id) = tc.get("id").and_then(|x| x.as_str()) {
                            if !id.is_empty() {
                                entry.0 = id.to_string();
                            }
                        }
                        if let Some(n) = tc["function"]["name"].as_str() {
                            entry.1.push_str(n);
                        }
                        if let Some(a) = tc["function"]["arguments"].as_str() {
                            entry.2.push_str(a);
                        }
                    }
                }
            }
            if consumed > 0 {
                buf.drain(..=consumed - 1);
            }
        }

        // Flush any trailing unterminated SSE data line at stream EOF
        for line in buf.lines() {
            let line = line.trim();
            if let Some(payload) = line.strip_prefix("data:").map(str::trim) {
                if payload == "[DONE]" {
                    saw_done = true;
                } else if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    if let Some(usage) = v.get("usage") {
                        prompt_tokens = usage["prompt_tokens"].as_i64().unwrap_or(prompt_tokens);
                        completion_tokens = usage["completion_tokens"].as_i64().unwrap_or(completion_tokens);
                    }
                    if let Some(fr) = v["choices"][0]["finish_reason"].as_str() {
                        if !fr.is_empty() {
                            finish_reason = fr.to_string();
                        }
                    }
                }
            }
        }
        if !saw_done && finish_reason.is_empty() && (!text.is_empty() || !tool_acc.is_empty()) {
            finish_reason = "truncated".to_string();
        }

        let rem = meta_parser.finish();
        if !rem.is_empty() {
            text.push_str(&rem);
            let mut g = turn.lock().unwrap();
            g.content.push_str(&rem);
            g.emit("text", json!({"delta": rem}));
        }

        let mut indices: Vec<usize> = tool_acc.keys().copied().collect();
        indices.sort_unstable();
        let tool_calls = indices
            .into_iter()
            .map(|idx| {
                let (id, name, args) = tool_acc.remove(&idx).unwrap();
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": if args.is_empty() { "{}".to_string() } else { args }},
                })
            })
            .collect();

        Ok(StepOutcome {
            text,
            tool_calls,
            prompt_tokens,
            completion_tokens,
            finish_reason,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_gemini_step(
        &self,
        cid: &str,
        model: &str,
        api_key: &str,
        messages: &[Value],
        tools: &[Value],
        turn: &Arc<Mutex<LiveTurn>>,
        meta_ctx: &mut StreamStepMetaCtx,
    ) -> Result<StepOutcome, String> {
        let mut system_parts = Vec::new();
        let mut contents = Vec::new();
        for m in messages {
            let role = m["role"].as_str().unwrap_or("user");
            if role == "system" {
                if let Some(s) = m["content"].as_str() {
                    system_parts.push(json!({"text": s}));
                }
                continue;
            }
            if role == "tool" {
                let name = m["tool_call_id"].as_str().unwrap_or("tool");
                contents.push(json!({
                    "role": "user",
                    "parts": [{"functionResponse": {"name": name, "response": {"output": m["content"]}}}]
                }));
                continue;
            }
            let gem_role = if role == "assistant" { "model" } else { "user" };
            let mut parts = Vec::new();
            if let Some(s) = m["content"].as_str() {
                if !s.is_empty() {
                    parts.push(json!({"text": s}));
                }
            }
            if let Some(tcs) = m["tool_calls"].as_array() {
                for tc in tcs {
                    let fname = tc["function"]["name"].as_str().unwrap_or("tool");
                    let fargs: Value = serde_json::from_str(
                        tc["function"]["arguments"].as_str().unwrap_or("{}"),
                    )
                    .unwrap_or_else(|_| json!({}));
                    parts.push(json!({"functionCall": {"name": fname, "args": fargs}}));
                }
            }
            if !parts.is_empty() {
                contents.push(json!({"role": gem_role, "parts": parts}));
            }
        }

        let mut payload = json!({"contents": contents});
        if !system_parts.is_empty() {
            payload["systemInstruction"] = json!({"parts": system_parts});
        }
        if !tools.is_empty() {
            let decls: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t["function"]["name"],
                        "description": t["function"]["description"],
                        "parameters": t["function"]["parameters"],
                    })
                })
                .collect();
            payload["tools"] = json!([{"functionDeclarations": decls}]);
        }

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:streamGenerateContent?alt=sse&key={api_key}"
        );
        let resp = self
            .http
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("Gemini request failed: {e}"))?;
        if !resp.status().is_success() {
            let st = resp.status();
            let err = resp.text().await.unwrap_or_default();
            return Err(format!("Gemini HTTP {st}: {}", truncate_chars(&err, 500)));
        }

        let cancel_notify = turn.lock().unwrap().cancel_notify.clone();
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        let mut prompt_tokens = 0i64;
        let mut completion_tokens = 0i64;
        let mut finish_reason = String::new();
        let mut meta_parser = StreamMetaParser::new(meta_ctx.enabled); // v5.3.8: see stream_openai_step

        loop {
            let chunk = tokio::select! {
                _ = cancel_notify.notified() => {
                    let rem = meta_parser.finish();
                    if !rem.is_empty() {
                        text.push_str(&rem);
                        let mut g = turn.lock().unwrap();
                        g.content.push_str(&rem);
                        g.emit("text", json!({"delta": rem}));
                    }
                    return Ok(StepOutcome { text, tool_calls: Vec::new(), prompt_tokens, completion_tokens, finish_reason: "cancelled".to_string() });
                }
                c = stream.next() => c,
            };
            let Some(item) = chunk else {
                break;
            };
            let bytes = item.map_err(|e| format!("Gemini stream error: {e}"))?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            // v5.3.5: offset-based line consumption with one drain per chunk
            // (the per-newline drain shifted the buffer per line — O(n^2)).
            let mut consumed = 0usize;
            while let Some(nl) = buf[consumed..].find('\n').map(|i| i + consumed) {
                let line = buf[consumed..nl].trim().to_string();
                consumed = nl + 1;
                if !line.starts_with("data:") {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line[5..].trim()) else {
                    continue;
                };
                if let Some(um) = v.get("usageMetadata") {
                    prompt_tokens = um["promptTokenCount"].as_i64().unwrap_or(prompt_tokens);
                    completion_tokens = um["candidatesTokenCount"]
                        .as_i64()
                        .unwrap_or(completion_tokens);
                }
                if let Some(fr) = v["candidates"][0]["finishReason"].as_str() {
                    if fr.eq_ignore_ascii_case("MAX_TOKENS") {
                        finish_reason = "length".to_string();
                    }
                }
                if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
                    for p in parts {
                        if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                            if !t.is_empty() {
                                let (parsed_meta, visible) = meta_parser.push(t);
                                if let Some((m_title, _)) = parsed_meta {
                                    if !m_title.is_empty()
                                        && meta_ctx.allow_ai_title
                                        && !meta_ctx.meta_from_llm
                                    {
                                        self.apply_live_chat_meta(cid, turn, &m_title, "");
                                        meta_ctx.meta_from_llm = true;
                                    }
                                }
                                if !visible.is_empty() {
                                    text.push_str(&visible);
                                    let mut g = turn.lock().unwrap();
                                    g.content.push_str(&visible);
                                    g.emit("text", json!({"delta": visible}));
                                }
                            }
                        }
                        if let Some(fc) = p.get("functionCall") {
                            let fname = fc["name"].as_str().unwrap_or("tool");
                            let fargs = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            // v5.3.5: unique per-call id (Gemini gives none). The bare
                            // function name collided when a step emitted parallel calls
                            // to the SAME tool — tool results and persisted tool cards
                            // then matched the wrong call.
                            let call_id = format!("call_gm_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
                            tool_calls.push(json!({
                                "id": call_id,
                                "type": "function",
                                "function": {"name": fname, "arguments": fargs.to_string()},
                            }));
                        }
                    }
                }
            }
            if consumed > 0 {
                buf.drain(..=consumed - 1);
            }
        }

        Ok(StepOutcome {
            text,
            tool_calls,
            prompt_tokens,
            completion_tokens,
            finish_reason,
        })
    }

    async fn compact_turn_messages(
        &self,
        _cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        upstream: &Value,
        messages: &mut Vec<Value>,
    ) {
        // v5.3.3: agy-CLI-style preservation. Message layout is
        //   [0] system prompt
        //   [1] pinned <initial_user_request> (verbatim root ask) — OPTIONAL
        //   [2..] resume-history wrapper + ack (optional), assistant/tool steps, current prompt
        // The pinned root request and the system prompt are NEVER compacted;
        // tool definitions live in the request payload and are never part of
        // `messages`, so they are untouched by construction (same guarantee the
        // agy CLI gives via its INITIAL_USER_REQUEST preservation).
        let sys = messages.first().cloned();
        let Some(sys) = sys else { return };
        let root = if messages.len() > 1 && is_pinned_root_message(&messages[1]) {
            Some(messages[1].clone())
        } else {
            None
        };
        let body_start = if root.is_some() { 2 } else { 1 };
        if messages.len() <= body_start + 4 {
            return;
        }
        let split_at = messages.len().saturating_sub(4);
        // v5.0.8: never cut between an assistant message carrying `tool_calls` and its
        // `tool` result messages — orphaned tool results make strict upstreams (and
        // llama.cpp) reject the whole request, which previously surfaced as a silently
        // truncated/failed turn right after compaction. Slide the split point forward
        // until the tail starts on a safe boundary (no leading `tool` role).
        let mut split_at = split_at;
        while split_at < messages.len()
            && messages[split_at]["role"].as_str() == Some("tool")
        {
            split_at += 1;
        }
        if split_at >= messages.len() || split_at <= body_start {
            // Degenerate: nothing compressible between the preserved prefix
            // (system + pinned root) and the tail — bail out WITHOUT emitting the
            // banner rather than rewrite for zero benefit.
            return;
        }
        {
            let mut g = turn.lock().unwrap();
            g.emit("compaction", json!({"active": true, "mode": "auto", "detail": "Compacting mid-turn context…"}));
        }
        let middle = &messages[body_start..split_at];
        // v5.3.3: digest with preservation tiers (mirrors the agy CLI's compacted
        // history: initial request + checkpoint + USER_MESSAGES verbatim +
        // ACTION_LOG one-liners; only tool outputs/agent reasoning are omitted).
        let digest = build_compaction_digest(middle);
        if digest.trim().is_empty() {
            let mut g = turn.lock().unwrap();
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
            let mut g = turn.lock().unwrap();
            g.emit("compaction", json!({"active": false, "mode": "auto"}));
        }
    }

    async fn request_approval(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        tool_name: &str,
        args: &Value,
        diff: &str,
    ) -> bool {
        let aid = Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let ap = PendingApproval {
            id: aid.clone(),
            conversation_id: cid.to_string(),
            tool_name: tool_name.to_string(),
            args: args.clone(),
            diff: diff.to_string(),
            created_at: now_ts(),
            tx: Arc::new(Mutex::new(Some(tx))),
        };
        let pub_json = ap.to_public_json();
        self.approvals.lock().unwrap().insert(aid.clone(), ap);
        turn.lock().unwrap().emit("approval_required", pub_json);

        let db_c = self.db.clone();
        let client_c = self.http.clone();
        let title = format!("Approval needed: {tool_name}");
        let body = format!("Tap to review pending {tool_name} action");
        let url = format!("/?cid={cid}");
        let tag = format!("approval-{aid}");
        tokio::spawn(async move {
            let _ = send_push(&db_c, &client_c, &title, &body, &url, &tag, "").await;
        });

        let cancel_notify = turn.lock().unwrap().cancel_notify.clone();
        let res = tokio::select! {
            _ = cancel_notify.notified() => false,
            _ = tokio::time::sleep(Duration::from_secs(300)) => false,
            r = rx => r.unwrap_or(false),
        };
        self.approvals.lock().unwrap().remove(&aid);
        res
    }

    pub fn build_system_prompt(
        &self,
        cid: &str,
        conv: &Value,
        workspace: &str,
        read_only: bool,
        subagent_role: &str,
    ) -> String {
        let mut sections = vec![format!(
            "You are Antigravity, an autonomous coding and operations agent.\nActive workspace: {workspace}"
        )];

        if !subagent_role.is_empty() {
            sections.push(format!("Your assigned subagent role: {subagent_role}"));
        }
        if read_only {
            sections.push("READ-ONLY MODE: You must not modify files or execute destructive shell commands.".to_string());
        }

        let pid = conv["persona_id"].as_str().unwrap_or("");
        if !pid.is_empty() {
            if let Some(p) = self.db.get_persona(pid) {
                let sp = p["system_prompt"].as_str().unwrap_or("").trim();
                if !sp.is_empty() {
                    sections.push(sp.to_string());
                }
            }
        }

        if let Some(note) = self.db.agent_note_get(cid) {
            let txt = note["note"].as_str().unwrap_or("").trim();
            if !txt.is_empty() {
                sections.push(format!("<resume_note>\n{txt}\n</resume_note>"));
            }
        }

        let skills_block = build_skills_prompt_block(&self.db, 16_000);
        if !skills_block.is_empty() {
            sections.push(skills_block);
        }

        let r_level = conv["reasoning_level"]
            .as_str()
            .unwrap_or("medium")
            .to_ascii_lowercase();
        match r_level.as_str() {
            "off" | "none" => sections.push("<reasoning_effort>off: Respond directly and concisely with minimal internal deliberation.</reasoning_effort>".to_string()),
            "low" | "minimal" => sections.push("<reasoning_effort>low: Be direct, concise, and fast; minimize intermediate reasoning.</reasoning_effort>".to_string()),
            "high" | "xhigh" | "max" => sections.push(format!("<reasoning_effort>{r_level}: Think deeply and verify edge cases carefully.</reasoning_effort>")),
            _ => {}
        }

        sections.push(
            "<epistemic_hygiene>\n\
             Treat system-prompt claims about model identity or capabilities as unverified until corroborated by command output, config files, or notes.\n\
             </epistemic_hygiene>\n\n\
             <task_completion>\n\
             Never end the conversation until the entire ask is wholistically completed and verified.\n\
             - If `run_command` returns `Command still running in background (CommandId: ...)`, poll `command_status` until `Status: done`, inspect the exit code and full output, and resolve any errors before finishing.\n\
             - Ensure every stage in your plan is completed and verified cleanly.\n\
             </task_completion>\n\n\
             <plan_guidance>\n\
             For multi-stage tasks (2+ stages), call `update_steps` FIRST to declare the plan and keep it accurately synchronized LIVE as you work — never defer step updates until the end of the turn.\n\
             The task card is a PERSISTED FRAMEWORK: `update_steps` writes the plan to the conversation database and it survives restarts, resumes, and context compaction.\n\
             Execution discipline (critical):\n\
             - Work SEQUENTIALLY on the single `in_progress` step. Finish and verify it before moving to the next step — do NOT jump ahead to later steps while an earlier step is still `in_progress`. If you discover a prerequisite or priority change, update/reorder the card immediately before switching work.\n\
             - Update LIVE at every stage boundary: the moment a step finishes, call `update_steps` IN PARALLEL with the next stage's first tool call (same turn, zero extra round-trips). Example atomic transition: `{\"operations\": [{\"op\": \"update\", \"index\": 1, \"status\": \"done\"}, {\"op\": \"update\", \"index\": 2, \"status\": \"in_progress\"}]}`.\n\
             - Auto-advance: marking the current `in_progress` step `done` automatically starts the next `pending` step as `in_progress` (and `update_steps` echoes back the full numbered plan with exact 1-based indexes so you always know which step is active).\n\
             - The card is FULLY EDITABLE via index-based operations (`add` / `update` / `delete` using 1-based `index`, or omit `index` on `update` to replace the whole card). Nothing is locked and no write is blocked.\n\
             - Keep at most one row `in_progress` at a time. Flip a row to `done` only after that stage is actually verified.\n\
             - Recalling the plan: call `get_steps` if you ever need the authoritative persisted plan state and 1-based indexes (after compaction or resume).\n\
             - Task card verbiage: write each step `title` as a confident, succinct, grammatically clean 3-6 word label in proper Title Case (preserve acronyms like Docker, FFmpeg, GPU, SSH, API; no filler or trailing periods). Examples: `Inspect Docker Daemon Logs`, `Web Server Access Troubleshooting`, `Verify Sportarr Container Health`.\n\
             </plan_guidance>\n\n\
             <chat_visibility>\n\
             Your chat text is a deliverable, not a running commentary. Mid-task chat is NEVER shown to the user; the app streams all tool calls, commands, and progress live, so mid-task chat is redundant overhead. While you are still working the task — reading files, running commands, calling tools, keeping the plan card current — stay SILENT in the chat: do NOT emit visible prose, status updates, progress narration, or speculative answers, because every token you stream mid-task is wasted compute and clutters the conversation.\n\
             - Emit your ONE user-facing chat response only on the FINAL turn — the closing message after the LAST tool result, once every plan step is `done` (or `skipped`/`failed`) and the ask is fully completed and verified. No chat response goes out earlier in the turn.\n\
             - Before writing any chat prose, ask: is there a tool call left to make, or a plan step still `in_progress` or `pending`? If yes — write ZERO prose and make the next tool call (and `update_steps`) instead. A text-only reply while steps remain open is a contract violation.\n\
             - Intermediate progress belongs in the persisted task card (`update_steps`), the activity stream, and tool calls — never in chat text.\n\
             - Do NOT end the turn with a text-only message while any plan step is still `in_progress` or `pending`; keep calling tools (and `update_steps`) until the work is actually finished.\n\
             - If the user asks a direct conversational question that needs no tools, answer it normally — this rule targets mid-task narration during multi-stage work, not ordinary replies.\n\
             - The final response may be thorough and well structured, but carries only results, decisions, and verification — not play-by-play narration of how you got there.\n\
             </chat_visibility>\n\n\
             <section_formatting>\n\
             When structuring answers, summaries, or artifacts with section headings, use confident, succinct, properly capitalized Title-Case headings that directly state the topic (preserve technical acronyms like Docker, FFmpeg, GPU, SSH, API; no filler phrases, quotes, or trailing colons/periods).\n\
             Examples: `Docker FFmpeg Verification`, `Daemon Removal Summary`, `Web Server Access Troubleshooting`, `Sportarr Container Setup`.\n\
             </section_formatting>"
                .to_string(),
        );

        if subagent_role.is_empty() {
            sections.push(
                "<conversation_title>\n\
                 At the very start of your response (first line, before any visible prose), emit a single compact hidden header:\n\
                 [[CHAT_TITLE: <3-5 word Title-Case label>]]\n\
                 Style rules:\n\
                 - Confident, direct, grammatically correct, and properly capitalized in Title Case.\n\
                 - Succinctly capture the core task or ask (preserve acronyms/names like Docker, FFmpeg, GPU, SSH, API).\n\
                 - Never include quotes, trailing periods, or filler prefixes (no \"Help with\", \"Question about\", or \"Checking\").\n\
                 - Reference examples:\n\
                   Run Docker FFmpeg Version\n\
                   Uninstall Unsloth And Daemon\n\
                   Web Server Access Troubleshooting\n\
                   Install Sportarr Docker Container\n\
                 The UI strips this line automatically and updates the sidebar chat title as you stream.\n\
                 </conversation_title>"
                    .to_string(),
            );
        }

        let _ = self;
        let _ = conv;
        sections.join("\n\n")
    }

    async fn perform_compaction(&self, cid: &str, upstream: &Value) {
        let msgs = self.db.get_messages(cid);
        let Some(last_id) = msgs.last().and_then(|m| m["id"].as_str()).map(str::to_string) else {
            return;
        };
        // v5.3.3: the root (first) user request is pinned OUTSIDE the digest so
        // the anchor summary can never paraphrase it away — on replay the root
        // is re-injected verbatim at the head (build_resume_history_capped keeps
        // it pinned) and the snapshot only ever covers what came after.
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
        // v5.4.0: invalidate canonical live transcript so the next turn
        // rebuilds cleanly from the new compaction anchor + pinned root.
        self.invalidate_live_transcript(cid);
    }

    pub async fn one_shot_completion(
        &self,
        upstream: &Value,
        prompt: &str,
        max_tokens: i64,
    ) -> Option<String> {
        // v5.1.3: mark this helper request in-flight so the main turn path
        // skips its Strata ensure_loaded probe (which POSTs /v1/load and can
        // reset the single slot, evicting the conversation's KV prefix).
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
        self.one_shot_completion_inner(upstream, prompt, max_tokens).await
    }

    async fn one_shot_completion_inner(
        &self,
        upstream: &Value,
        prompt: &str,
        max_tokens: i64,
    ) -> Option<String> {
        let base_url = upstream["base_url"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches('/');
        if base_url.is_empty() {
            tracing::warn!("one_shot_completion skipped: empty base_url");
            return None;
        }
        let api_key = upstream["api_key"].as_str().unwrap_or("");
        let model = upstream["model"].as_str().unwrap_or("default");
        let budget = max_tokens.max(512);
        if upstream["type"].as_str() == Some("gemini") {
            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={api_key}"
            );
            let resp = self
                .http
                .post(&url)
                .json(&json!({
                    "contents": [{"parts": [{"text": prompt}]}],
                    "generationConfig": {"maxOutputTokens": budget, "temperature": 0.2},
                }))
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                tracing::warn!("one_shot_completion Gemini HTTP {}", resp.status());
                return None;
            }
            let v: Value = resp.json().await.ok()?;
            let parts = v["candidates"][0]["content"]["parts"].as_array()?;
            let out: String = parts
                .iter()
                .filter(|p| !p.get("thought").and_then(|t| t.as_bool()).unwrap_or(false))
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            let cleaned = strip_thinking_blocks(&out);
            return if cleaned.is_empty() { None } else { Some(cleaned) };
        }

        let url = format!("{base_url}/chat/completions");
        let messages = json!([{"role": "user", "content": prompt}]);
        let send_chat = |with_no_think: bool| {
            let mut body = json!({
                "model": model,
                "messages": messages,
                "max_tokens": budget,
                "temperature": 0.2,
                "stream": false,
            });
            if with_no_think {
                body["reasoning_effort"] = json!("none");
                body["chat_template_kwargs"] = json!({"enable_thinking": false});
            }
            let mut req = self.http.post(&url).json(&body);
            if !api_key.is_empty() && api_key != "none" {
                req = req.bearer_auth(api_key);
            }
            req.timeout(Duration::from_secs(30)).send()
        };

        let mut resp = match send_chat(true).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("one_shot_completion request failed: {e}");
                return None;
            }
        };
        if resp.status().as_u16() == 400 || resp.status().as_u16() == 422 {
            resp = match send_chat(false).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("one_shot_completion retry failed: {e}");
                    return None;
                }
            };
        }
        if !resp.status().is_success() {
            let st = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
            tracing::warn!(
                "one_shot_completion HTTP {} from {}: {}",
                st,
                url,
                truncate_chars(&err_txt, 200)
            );
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        let raw = v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("");
        let cleaned = strip_thinking_blocks(raw);
        if cleaned.is_empty() {
            tracing::warn!(
                "one_shot_completion returned empty visible content (model={})",
                model
            );
            None
        } else {
            Some(cleaned)
        }
    }

    pub fn schedule_conversation_summary(self: &Arc<Self>, cid: &str) {
        // v5.1.5: HARD-ONCE semantics. The sidebar title/summary is generated
        // exactly ONCE — on the first message of a new conversation. That one
        // update is delivered by the instant auto-title + the streamed
        // [[CHAT_TITLE: ...]] header (zero extra requests). This background
        // pass is only a safety net for the rare first turn where the title is
        // STILL generic at turn end (the model streamed no header). A
        // conversation whose title is already set is NEVER re-summarized in the
        // background: no recurring throttle, no per-turn transcript scans, and
        // no stray post-turn LLM call that could hit Strata as a "brand new
        // chat" and evict the conversation's KV prefix (the reported
        // memory-dump symptom).
        {
            let conv = self.db.get_conversation(cid);
            let Some(c) = conv else { return };
            let existing_title = c["title"].as_str().unwrap_or("");
            let is_generic = existing_title.is_empty()
                || existing_title == "New Chat"
                || existing_title.starts_with("Chat ");
            if !is_generic {
                tracing::debug!("schedule_conversation_summary: title already set once; never re-updating");
                return;
            }
        }

        {
            let mut inflight = self.summary_inflight.lock().unwrap();
            if !inflight.insert(cid.to_string()) {
                return;
            }
        }
        let this = self.clone();
        let cid_s = cid.to_string();
        tokio::spawn(async move {
            let _ = this.refresh_conversation_summary(&cid_s, false).await;
            this.summary_inflight.lock().unwrap().remove(&cid_s);
        });
    }

    pub async fn refresh_conversation_summary(&self, cid: &str, force: bool) -> Value {
        let Some(conv) = self.db.get_conversation(cid) else {
            return json!({"ok": false, "error": "Conversation not found"});
        };
        let msgs = self.db.get_messages(cid);
        if msgs.is_empty() {
            return json!({"ok": true, "summary": "", "conversation": conv});
        }
        let transcript = conversation_summary_transcript(&msgs, 8, 700);
        let mut cfg = load_config_cached(&self.db);
        if let Some(m) = conv["model"].as_str().filter(|s| !s.is_empty()) {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("model".to_string(), json!(m));
            }
        }
        let upstream = get_provider_upstream(&cfg);
        let existing_title = conv["title"].as_str().unwrap_or("");
        let is_generic = existing_title.is_empty()
            || existing_title == "New Chat"
            || existing_title.starts_with("Chat ");

        // v5.1.3: only call the LLM when there is something to update. Previously
        // this fired a one-shot completion after EVERY turn (even when the title
        // was already set and force=false), which meant a stray 20-200 token
        // request hit Strata right after the main turn finished — the exact
        // "brand new chat" symptom the user reported. Now: skip entirely unless
        // (a) the title is generic AND we are allowed to set it, or (b) force=true.
        if !is_generic && !force {
            return json!({"ok": true, "title": existing_title, "summary": "", "conversation": conv});
        }

        let prompt = format!(
            "Write ONE confident, succinct, grammatically clean chat title (3-5 words) in proper Title Case that directly names the user's core ask.\n\
             Rules:\n\
             - Preserve acronyms/names (Docker, FFmpeg, GPU, SSH, API, MCP).\n\
             - No quotes, no trailing punctuation, no filler (\"Help With\", \"Discussion Of\", \"User Wants\").\n\
             - Examples:\n\
               Run Docker FFmpeg Version\n\
               Uninstall Unsloth And Daemon\n\
               Web Server Access Troubleshooting\n\
               Install Sportarr Docker Container\n\
             Reply ONLY with:\nTITLE: <title>\n\n{transcript}"
        );
        let raw = self.one_shot_completion(&upstream, &prompt, 48).await;
        let (mut new_title, _) = raw
            .as_deref()
            .map(|r| parse_title_and_summary(&strip_chat_meta_tags(r)))
            .unwrap_or_default();

        if !is_generic && !force {
            new_title.clear();
        }
        let mut updates = serde_json::Map::new();
        if !new_title.is_empty() {
            updates.insert("title".to_string(), json!(new_title));
        }
        updates.insert("summary".to_string(), json!(""));
        let updated = self.db.update_conversation_fields(cid, &updates);
        if let Some(turn) = self.get_live_turn(cid) {
            let mut g = turn.lock().unwrap();
            if !new_title.is_empty() {
                g.emit("title", json!({"title": new_title}));
            }
        }
        json!({"ok": true, "title": new_title, "summary": "", "conversation": updated})
    }

    fn apply_live_chat_meta(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        title: &str,
        summary: &str,
    ) {
        let mut updates = serde_json::Map::new();
        if !title.is_empty() {
            updates.insert("title".to_string(), json!(title));
        }
        if !summary.is_empty() {
            updates.insert("summary".to_string(), json!(summary));
        }
        if updates.is_empty() {
            return;
        }
        let _ = self.db.update_conversation_fields(cid, &updates);
        let mut g = turn.lock().unwrap();
        if !title.is_empty() {
            g.emit("title", json!({"title": title}));
        }
        if !summary.is_empty() {
            g.emit("summary", json!({"summary": summary}));
        }
    }

    async fn send_turn_push(
        &self,
        cid: &str,
        reply_text: &str,
        upstream: &Value,
        turn_messages: &[Value],
        tools: &[Value],
    ) {
        // v5.1.6: the push summary is generated IN THE CHAT CONTEXT — a real
        // chat/completions request whose response is persisted as a HIDDEN
        // message (add_message_with_flags) that the UI never renders but every
        // later request replays.
        // v5.3.9 + v5.4.0: the request transcript is the MAIN TURN'S OWN final
        // message array plus the trailing bookkeeping ask, AND the request body
        // carries the EXACT SAME `tools` + template parameters as
        // `stream_openai_step` (no omitted `tools`, no `reasoning_effort: none`
        // / `enable_thinking: false` overrides that alter the rendered system
        // prompt). When the engine evaluates this request, we also append the
        // `[user(BOOKKEEPING), assistant(summary)]` pair to `live_transcript`
        // so Turn N+1 stays 100% byte-identical with the engine's warm KV cache.
        use crate::push::list_subscriptions;
        let subs = list_subscriptions(&self.db);
        let conv_title = self
            .db
            .get_conversation(cid)
            .and_then(|c| c["title"].as_str().map(str::to_string))
            .unwrap_or_else(|| "Antigravity".to_string());
        let fallback = fallback_push_summary(reply_text);

        if subs.is_empty() {
            // v5.1.3: no push subscriptions — skip the LLM helper entirely and
            // send the deterministic fallback snippet. Still no standalone
            // request: nothing to notify, and the KV slot + live_transcript stay untouched.
            tracing::debug!("send_turn_push: no subscriptions; using fallback snippet");
            let _ = send_push(
                &self.db,
                &self.http,
                &format!("{conv_title} — done"),
                &fallback,
                &format!("/?cid={cid}"),
                &format!("turn-{cid}"),
                "",
            )
            .await;
            return;
        }

        let mut ctx_messages = build_bookkeeping_messages(turn_messages, reply_text);
        if ctx_messages.is_empty() {
            tracing::warn!("send_turn_push: empty turn transcript; using fallback snippet");
            let _ = send_push(
                &self.db,
                &self.http,
                &format!("{conv_title} — done"),
                &fallback,
                &format!("/?cid={cid}"),
                &format!("turn-{cid}"),
                "",
            )
            .await;
            return;
        }

        let (summary, llm_evaluated) = match self
            .context_bookkeeping_completion(cid, &ctx_messages, tools, upstream, 128)
            .await
        {
            Some(raw) => {
                let s = clean_push_text(&raw, 140);
                if s.is_empty() {
                    tracing::warn!("send_turn_push empty after clean; using fallback");
                    (fallback, true)
                } else {
                    tracing::info!("send_turn_push in-context LLM summary: {}", s);
                    (s, true)
                }
            }
            None => {
                tracing::warn!("send_turn_push fell back to snippet summary");
                (fallback, false)
            }
        };

        // v5.4.0: ONLY advance `live_transcript` when the LLM engine actually
        // evaluated the bookkeeping request (so `live_transcript` matches what
        // is now in the engine's KV cache). If the call failed/skipped, leave
        // `live_transcript` at the pre-bookkeeping turn end.
        if llm_evaluated {
            ctx_messages.push(json!({"role": "assistant", "content": &summary}));
            self.save_live_transcript(cid, &ctx_messages);
        }

        // v5.1.6: persist the summary as a HIDDEN bookkeeping message so cold
        // DB replays retain it while the chat UI never renders it. Best-effort:
        // a failed write never blocks the push.
        let _ = self.db.add_message_with_flags(
            cid,
            "assistant",
            &summary,
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
            true,
        );

        let _ = send_push(
            &self.db,
            &self.http,
            &format!("{conv_title} — done"),
            &summary,
            &format!("/?cid={cid}"),
            &format!("turn-{cid}"),
            "",
        )
        .await;
    }

    /// v5.1.6 / v5.4.0: in-context bookkeeping completion — sends `messages`
    /// (the full conversation replay + the bookkeeping ask) WITH the exact same
    /// `tools` and chat-template parameters as `stream_openai_step` so the
    /// engine's KV cache stays 100% warm and the model answers about THIS
    /// conversation without re-prefilling or evicting the main turn's KV slot.
    async fn context_bookkeeping_completion(
        &self,
        cid: &str,
        messages: &[Value],
        tools: &[Value],
        upstream: &Value,
        max_tokens: i64,
    ) -> Option<String> {
        // Mark in-flight so a concurrent turn start skips its Strata
        // ensure_loaded probe (which can reset the single slot / KV prefix).
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
        let base_url = upstream["base_url"].as_str().unwrap_or("").trim_end_matches('/');
        if base_url.is_empty() {
            tracing::warn!("context_bookkeeping_completion skipped: empty base_url");
            return None;
        }
        let api_key = upstream["api_key"].as_str().unwrap_or("");
        let model = upstream["model"].as_str().unwrap_or("default");
        let budget = max_tokens.max(512);

        // Gemini path: extract the system message into systemInstruction and
        // flatten the remaining transcript into one text block.
        if upstream["type"].as_str() == Some("gemini") {
            let mut sys_text = String::new();
            let mut rest: Vec<&Value> = Vec::new();
            for m in messages {
                if m["role"].as_str() == Some("system") && sys_text.is_empty() {
                    sys_text = m["content"].as_str().unwrap_or("").to_string();
                } else {
                    rest.push(m);
                }
            }
            let flat: String = rest
                .iter()
                .map(|m| {
                    let role = m["role"].as_str().unwrap_or("user");
                    format!("[{}]: {}", role.to_uppercase(), m["content"].as_str().unwrap_or(""))
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={api_key}"
            );
            let mut body = json!({
                "contents": [{"parts": [{"text": flat}]}],
                "generationConfig": {"maxOutputTokens": budget, "temperature": 0.2},
            });
            if !sys_text.is_empty() {
                body["systemInstruction"] = json!({"parts": [{"text": sys_text}]});
            }
            let resp = self
                .http
                .post(&url)
                .json(&body)
                .timeout(Duration::from_secs(60))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                tracing::warn!("context_bookkeeping_completion Gemini HTTP {}", resp.status());
                return None;
            }
            let v: Value = resp.json().await.ok()?;
            let parts = v["candidates"][0]["content"]["parts"].as_array()?;
            let out: String = parts
                .iter()
                .filter(|p| !p.get("thought").and_then(|t| t.as_bool()).unwrap_or(false))
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            let cleaned = strip_thinking_blocks(&out);
            return if cleaned.is_empty() { None } else { Some(cleaned) };
        }

        let url = format!("{base_url}/chat/completions");
        let body = build_bookkeeping_request_body(model, messages, tools, max_tokens);
        let mut req = self.http.post(&url).json(&body);
        if !api_key.is_empty() && api_key != "none" {
            req = req.bearer_auth(api_key);
        }
        let resp = match req.timeout(Duration::from_secs(120)).send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("context_bookkeeping_completion request failed: {e}");
                return None;
            }
        };
        if !resp.status().is_success() {
            let st = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
            tracing::warn!(
                "context_bookkeeping_completion HTTP {} from {} (cid={}): {}",
                st,
                url,
                cid,
                truncate_chars(&err_txt, 200)
            );
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        let cleaned = strip_thinking_blocks(raw);
        if cleaned.is_empty() {
            tracing::warn!(
                "context_bookkeeping_completion returned empty visible content (model={})",
                model
            );
            None
        } else {
            Some(cleaned)
        }
    }

    // --------------------------------------------------------- Subagents
    #[allow(clippy::too_many_arguments)]
    pub fn launch_subagent(
        self: &Arc<Self>,
        parent_cid: &str,
        prompt: &str,
        title: &str,
        batch_id: &str,
        role: &str,
        model: &str,
        workspace: &str,
        read_only: bool,
    ) -> Result<Value, String> {
        if !self.subagents_enabled() {
            return Err("Subagents are disabled in settings".to_string());
        }
        let parent = self
            .db
            .get_conversation(parent_cid)
            .ok_or_else(|| "Parent conversation not found".to_string())?;
        let ws = if !workspace.is_empty() {
            workspace.to_string()
        } else {
            parent["workspace"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(get_default_workspace)
        };
        let eff_title = if !title.is_empty() {
            title.to_string()
        } else if !role.is_empty() {
            role.to_string()
        } else {
            truncate_chars(prompt, 48)
        };
        let child_model = if !model.is_empty() {
            model
        } else {
            parent["model"].as_str().unwrap_or("")
        };
        let child_conv = self
            .db
            .create_conversation(
                &format!("[Subagent] {eff_title}"),
                &ws,
                parent["proxy_mode"].as_str().unwrap_or("auto"),
                parent["backend"].as_str().unwrap_or("auto"),
                child_model,
                parent["persona_id"].as_str().unwrap_or(""),
                true,
                true,
                true,
                false,
                &[],
                "medium",
            )
            .map_err(|e| e.to_string())?;
        let child_cid = child_conv["id"].as_str().unwrap_or("").to_string();
        let run = self
            .db
            .subagent_run_create(
                parent_cid,
                &eff_title,
                prompt,
                &child_cid,
                batch_id,
                role,
                model,
                &ws,
                "subagent",
            )
            .map_err(|e| e.to_string())?;
        let rid = run["id"].as_str().unwrap_or("").to_string();

        let notify = Arc::new(Notify::new());
        self.subagent_cancels
            .lock()
            .unwrap()
            .insert(rid.clone(), notify.clone());

        let this = self.clone();
        let rid_c = rid.clone();
        let parent_c = parent_cid.to_string();
        let child_c = child_cid.clone();
        let prompt_c = prompt.to_string();
        let role_c = role.to_string();
        let model_c = model.to_string();

        let handle = tokio::spawn(async move {
            this.run_subagent_task(
                rid_c,
                parent_c,
                child_c,
                prompt_c,
                role_c,
                model_c,
                read_only,
                notify,
            )
            .await;
        });
        self.subagent_tasks.lock().unwrap().insert(rid.clone(), handle);

        Ok(self.db.subagent_run_get(&rid).unwrap_or_else(|| json!({"id": rid})))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_subagent_task(
        self: Arc<Self>,
        rid: String,
        parent_cid: String,
        child_cid: String,
        prompt: String,
        role: String,
        model: String,
        read_only: bool,
        notify: Arc<Notify>,
    ) {
        let cfg = load_config_cached(&self.db);
        let single_slot = get_full_status_cached(&self.http, &cfg)
            .await
            .get("concurrency_serving")
            .and_then(|v| v.as_i64())
            == Some(1);

        let _slot_guard = if single_slot {
            self.held_subagent_locks.lock().unwrap().insert(rid.clone());
            Some(self.single_slot_subagent_lock.lock().await)
        } else {
            None
        };

        self.db
            .subagent_run_update(&rid, Some("running"), None, None, Some("running"), None);

        let gen = {
            let mut gens = self.turn_gens.lock().unwrap();
            let n = gens.get(&child_cid).copied().unwrap_or(0) + 1;
            gens.insert(child_cid.clone(), n);
            n
        };
        let turn = Arc::new(Mutex::new(LiveTurn::new(&child_cid, gen, &prompt, false)));
        self.turns
            .lock()
            .unwrap()
            .insert(child_cid.clone(), turn.clone());
        // v5.3.7: remember this LiveTurn so the subagent's completed turn can be
        // dropped from `turns` — otherwise every subagent conversation leaked a
        // finished LiveTurn (event history, content, file snapshots) forever.
        let inserted_turn = turn.clone();

        let turn_cancel = turn.lock().unwrap().cancel_notify.clone();
        let relay = tokio::spawn(async move {
            notify.notified().await;
            turn_cancel.notify_waiters();
        });

        Box::pin(self.execute_single_turn(
            &child_cid,
            &turn,
            &prompt,
            false,
            if model.is_empty() { None } else { Some(model.as_str()) },
            read_only,
            &role,
            &rid,
        ))
        .await;
        relay.abort();

        let cancelled = turn.lock().unwrap().cancelled;
        let out_text = turn.lock().unwrap().content.clone();
        let status = if cancelled {
            "cancelled"
        } else if out_text.starts_with("Error:") {
            "error"
        } else {
            "done"
        };
        self.db.subagent_run_update(
            &rid,
            Some(status),
            if status == "done" { Some(&out_text) } else { None },
            if status == "error" { Some(&out_text) } else { None },
            Some(status),
            None,
        );

        self.held_subagent_locks.lock().unwrap().remove(&rid);
        self.subagent_tasks.lock().unwrap().remove(&rid);
        self.subagent_cancels.lock().unwrap().remove(&rid);

        if let Some(parent_turn) = self.turns.lock().unwrap().get(&parent_cid).cloned() {
            if let Some(run) = self.db.subagent_run_get(&rid) {
                parent_turn
                    .lock()
                    .unwrap()
                    .emit("subagent_update", json!({"run": run}));
            }
        }
        // v5.3.7 leak fix: drop the completed child LiveTurn (see insertion note).
        // Reconnect replay for a finished turn comes from persisted messages, not
        // from this in-memory overlay.
        {
            let mut turns = self.turns.lock().unwrap();
            if turns.get(&child_cid).map(|t| Arc::ptr_eq(t, &inserted_turn)).unwrap_or(false) {
                turns.remove(&child_cid);
            }
        }
    }

    /// v5.3.7 leak fix: drop finished LiveTurns that have been done for longer
    /// than the retention window. Finished turns are superseded by persisted
    /// messages for both UI replay and reconnect (build_turn_sse_response only
    /// replays `history` while !done), so retaining them forever only leaks
    /// memory (event history, content, file snapshots). done_since tracks when
    /// each turn first observed done; anything not done yet is kept.
    pub fn sweep_finished_turns(&self) {
        const TURN_RETENTION_SECS: f64 = 2.0 * 3600.0;
        let now = now_ts();
        let cids: Vec<String> = self.turns.lock().unwrap().keys().cloned().collect();
        for cid in cids {
            let is_done = {
                let g = self.turns.lock().unwrap().get(&cid).cloned();
                match g {
                    None => false,
                    Some(t) => t.lock().unwrap().done,
                }
            };
            if !is_done {
                self.turn_done_since.lock().unwrap().remove(&cid);
                continue;
            }
            let first_done = *self.turn_done_since.lock().unwrap().entry(cid.clone()).or_insert(now);
            if now - first_done >= TURN_RETENTION_SECS {
                self.turn_done_since.lock().unwrap().remove(&cid);
                self.turns.lock().unwrap().remove(&cid);
            }
        }
    }

    pub async fn launch_subagent_batch(
        self: &Arc<Self>,
        parent_cid: &str,
        items: &[Value],
        max_parallel: usize,
    ) -> Result<Value, String> {
        if !self.subagents_enabled() {
            return Err("Subagents are disabled in settings".to_string());
        }
        let batch_id = Uuid::new_v4().simple().to_string()[..12].to_string();
        let sem = Arc::new(Semaphore::new(max_parallel.max(1)));
        let mut runs = Vec::new();
        for item in items {
            let prompt = item["prompt"].as_str().unwrap_or("").trim();
            if prompt.is_empty() {
                continue;
            }
            let _p = sem.acquire().await.ok();
            let r = self.launch_subagent(
                parent_cid,
                prompt,
                item["title"].as_str().unwrap_or(""),
                &batch_id,
                item["role"].as_str().unwrap_or(""),
                item["model"].as_str().unwrap_or(""),
                item["workspace"].as_str().unwrap_or(""),
                item["read_only"].as_bool().unwrap_or(false),
            )?;
            runs.push(r);
        }
        Ok(json!({
            "batch_id": batch_id,
            "runs": runs,
            "stats": self.db.subagent_batch_stats(&batch_id),
        }))
    }

    pub fn cancel_subagent(&self, rid: &str) -> bool {
        if let Some(n) = self.subagent_cancels.lock().unwrap().get(rid).cloned() {
            n.notify_waiters();
        }
        if let Some(run) = self.db.subagent_run_get(rid) {
            if let Some(cid) = run["child_conversation_id"].as_str() {
                self.cancel_turn(cid);
            }
            self.db.subagent_run_update(
                rid,
                Some("cancelled"),
                None,
                Some("Cancelled by user"),
                Some("cancelled"),
                None,
            );
            return true;
        }
        false
    }

    pub fn steer_subagent(self: &Arc<Self>, rid: &str, text: &str) -> Result<Value, String> {
        let run = self
            .db
            .subagent_run_get(rid)
            .ok_or_else(|| "Subagent run not found".to_string())?;
        let cid = run["child_conversation_id"].as_str().unwrap_or("");
        if cid.is_empty() {
            return Err("Subagent has no conversation".to_string());
        }
        let (queued, _) = self.start_or_queue(cid, text);
        Ok(json!({"ok": true, "queued": queued, "run": run}))
    }

    pub async fn retry_subagent(self: &Arc<Self>, rid: &str) -> Result<Value, String> {
        let run = self
            .db
            .subagent_run_get(rid)
            .ok_or_else(|| "Subagent run not found".to_string())?;
        if run["status"].as_str() == Some("running") {
            return Err("Subagent is still running".to_string());
        }
        self.launch_subagent(
            run["parent_conversation_id"].as_str().unwrap_or(""),
            run["prompt"].as_str().unwrap_or(""),
            run["title"].as_str().unwrap_or(""),
            run["batch_id"].as_str().unwrap_or(""),
            run["role"].as_str().unwrap_or(""),
            run["model"].as_str().unwrap_or(""),
            run["workspace"].as_str().unwrap_or(""),
            run["read_only"].as_bool().unwrap_or(false),
        )
    }

    pub fn cancel_batch(&self, batch_id: &str) -> usize {
        let runs = self.db.subagent_runs_list(None, 200, batch_id);
        let mut count = 0;
        for r in runs {
            if matches!(r["status"].as_str(), Some("queued" | "running")) {
                if let Some(id) = r["id"].as_str() {
                    if self.cancel_subagent(id) {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    pub async fn retry_failed_batch(self: &Arc<Self>, batch_id: &str) -> Vec<Value> {
        let runs = self.db.subagent_runs_list(None, 200, batch_id);
        let mut launched = Vec::new();
        for r in runs {
            if matches!(r["status"].as_str(), Some("error" | "cancelled")) {
                if let Some(id) = r["id"].as_str() {
                    if let Ok(new_run) = self.retry_subagent(id).await {
                        launched.push(new_run);
                    }
                }
            }
        }
        launched
    }

    pub async fn steer_workflow_step(
        self: &Arc<Self>,
        wf_id: &str,
        step_no: i64,
        text: &str,
    ) -> Result<Value, String> {
        let st = self
            .db
            .workflow_step_get(wf_id, step_no)
            .ok_or_else(|| format!("Step {step_no} not found"))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Steer text is required".to_string());
        }
        let rid = st["run_id"].as_str().unwrap_or("");
        if !rid.is_empty() {
            if let Some(run) = self.db.subagent_run_get(rid) {
                if run["status"].as_str() == Some("running") {
                    let _ = self.steer_subagent(rid, trimmed);
                    let clip: String = trimmed.chars().take(2000).collect();
                    self.db.workflow_step_update(
                        wf_id, step_no, None, None, None, None, None, None, None, None, Some(&clip),
                    );
                    return Ok(self.db.workflow_step_get(wf_id, step_no).unwrap_or_else(|| json!({})));
                }
            }
        }
        let cid = st["child_conversation_id"].as_str().unwrap_or("");
        if !cid.is_empty() && self.is_running(cid) {
            self.start_or_queue(cid, trimmed);
            let clip: String = trimmed.chars().take(2000).collect();
            self.db.workflow_step_update(
                wf_id, step_no, None, None, None, None, None, None, None, None, Some(&clip),
            );
            return Ok(self.db.workflow_step_get(wf_id, step_no).unwrap_or_else(|| json!({})));
        }
        Err("Step is not running (nothing to steer)".to_string())
    }

    pub async fn retry_workflow_step(
        self: &Arc<Self>,
        wf_id: &str,
        step_no: i64,
    ) -> Result<Value, String> {
        let st = self
            .db
            .workflow_step_get(wf_id, step_no)
            .ok_or_else(|| format!("Step {step_no} not found"))?;
        if st["status"].as_str() == Some("running") {
            return Err("Step is still running".to_string());
        }
        self.db.workflow_step_update(
            wf_id,
            step_no,
            Some("pending"),
            Some(""),
            Some(""),
            None,
            None,
            Some(0),
            None,
            None,
            None,
        );
        if let Some(wf) = self.db.workflow_get(wf_id) {
            if !self.is_workflow_running(wf_id)
                && matches!(wf["status"].as_str(), Some("done" | "error" | "cancelled" | "running"))
            {
                self.db.workflow_update(wf_id, Some("running"), None, None);
                let mgr_c = self.clone();
                let db_c = self.db.clone();
                let wid_c = wf_id.to_string();
                tokio::spawn(async move {
                    crate::workflows::run_workflow(mgr_c, db_c, wid_c, true).await;
                });
            }
        }
        Ok(self.db.workflow_step_get(wf_id, step_no).unwrap_or_else(|| json!({})))
    }

    pub async fn cancel_workflow(&self, wf_id: &str) -> Value {
        self.workflows_cancelled
            .lock()
            .unwrap()
            .insert(wf_id.to_string());
        self.db
            .workflow_update(wf_id, Some("cancelled"), None, Some(now_ts()));
        for s in self.db.workflow_steps_list(wf_id) {
            if matches!(s["status"].as_str(), Some("pending" | "running")) {
                if let Some(no) = s["step_no"].as_i64() {
                    self.db.workflow_step_update(
                        wf_id,
                        no,
                        Some("cancelled"),
                        None,
                        Some("Workflow cancelled"),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                }
                if let Some(rid) = s["run_id"].as_str() {
                    if !rid.is_empty() {
                        self.cancel_subagent(rid);
                    }
                }
            }
        }
        json!({"workflow": self.db.workflow_get(wf_id)})
    }

    pub async fn launch_workflow_template(
        self: &Arc<Self>,
        tid: &str,
        cid: &str,
    ) -> Result<Value, String> {
        let tpl = self
            .db
            .wf_template_get(tid)
            .ok_or_else(|| "Template not found".to_string())?;
        let steps_raw = tpl["steps"].as_array().cloned().unwrap_or_default();
        let normalized = crate::workflows::normalize_spec(&steps_raw)?;
        let title = tpl["name"].as_str().unwrap_or("Workflow");
        let wf = self
            .db
            .workflow_create(cid, title, &normalized)
            .map_err(|e| e.to_string())?;
        let wid = wf["id"].as_str().unwrap_or("").to_string();
        let mgr_c = self.clone();
        let db_c = self.db.clone();
        let wid_c = wid.clone();
        tokio::spawn(async move {
            crate::workflows::run_workflow(mgr_c, db_c, wid_c, true).await;
        });
        Ok(json!({
            "workflow": self.db.workflow_get(&wid),
            "steps": self.db.workflow_steps_list(&wid),
        }))
    }

    pub async fn context_usage(&self, cid: &str) -> Value {
        let cfg = load_config_cached(&self.db);
        let conv = self.db.get_conversation(cid);
        let saved_ctx_used = conv
            .as_ref()
            .and_then(|c| c["context_used"].as_i64())
            .unwrap_or(0);
        let gkey = get_gemini_api_key(&self.db);
        let status = get_unified_status(&self.http, &cfg, &gkey).await;
        let native_max = status["context_size"]
            .as_i64()
            .or_else(|| status["strata"]["context_size"].as_i64())
            .unwrap_or(131072);

        let mut tokens_used = saved_ctx_used;
        let live_ctx = get_live_context(&self.http, &cfg).await;
        if let Some(used) = live_ctx.get("tokens_used").and_then(|v| v.as_i64()) {
            if used > 0 {
                tokens_used = used;
            }
        } else if let Some((_, row)) = read_last_usage() {
            let pn = row["prompt_n"].as_i64().unwrap_or(0);
            let pred = row["predicted_n"].as_i64().unwrap_or(0);
            if pn + pred > tokens_used {
                tokens_used = pn + pred;
            }
        }
        let max_ctx = native_max.max(4096);
        let pct = ((tokens_used as f64 / max_ctx as f64) * 100.0).min(100.0);
        json!({
            "tokens_used": tokens_used,
            "context_size": max_ctx,
            "percent": (pct * 10.0).round() / 10.0,
            "live": live_ctx,
        })
    }

    pub fn get_internal_proxy_info(&self) -> String {
        get_internal_proxy_base_url()
    }
}

struct StepOutcome {
    text: String,
    tool_calls: Vec<Value>,
    prompt_tokens: i64,
    completion_tokens: i64,
    finish_reason: String,
}

fn estimate_messages_tokens(messages: &[Value]) -> usize {
    // v5.3.5: sum the raw argument/name string lengths instead of re-serializing
    // every tool_calls array per estimate (the compaction check calls this once
    // per step; to_string() re-serialization dominated on long turns).
    let chars: usize = messages
        .iter()
        .map(|m| {
            let mut n = m["content"].as_str().map_or(0, str::len);
            if let Some(Value::Array(tcs)) = m.get("tool_calls") {
                for tc in tcs {
                    n += 24; // structural overhead approximation
                    n += tc["function"]["name"].as_str().map_or(0, str::len);
                    n += tc["function"]["arguments"].as_str().map_or(0, str::len);
                }
            }
            n
        })
        .sum();
    (chars as f64 / 3.5) as usize
}

/// True when `text` contains a (possibly partial) leaked tool-call XML fragment.
/// Pruning must never slice these mid-tag: a half-written `<tool_call>` in
/// persisted/replayed content is exactly what renders the false "Truncated /
/// unparsed tool call" warning card in the UI.
pub fn contains_leaked_tool_markup(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("tool_call") || low.contains("<function=") || low.contains("<parameter=")
}

pub fn strip_leaked_tool_call_from_turn(g: &mut LiveTurn) {
    // rfind runs on the lowercased copy; clamp to a char boundary before truncating
    // the original to avoid a panic when case folding shifts byte offsets.
    let low = g.content.to_ascii_lowercase();
    if let Some(pos) = low.rfind("<tool_call>") {
        let pos = floor_char_boundary(&g.content, pos);
        g.content.truncate(pos);
        let trimmed_len = floor_char_boundary(g.content.trim_end(), g.content.trim_end().len());
        g.content.truncate(trimmed_len);
    } else if let Some(pos) = low.rfind("<function=") {
        let pos = floor_char_boundary(&g.content, pos);
        g.content.truncate(pos);
        let trimmed_len = floor_char_boundary(g.content.trim_end(), g.content.trim_end().len());
        g.content.truncate(trimmed_len);
    }
}

/// Remove COMPLETE leaked `<tool_call>...</tool_call>` blocks from accumulated turn
/// content so the UI never renders them as "Truncated / unparsed tool call" warnings.
/// Incomplete fragments are left for `strip_leaked_tool_call_from_turn` (re-issue nudge).
pub fn strip_complete_leaked_calls_from_turn(g: &mut LiveTurn) {
    let mut content = std::mem::take(&mut g.content);
    loop {
        let low = content.to_ascii_lowercase();
        let Some(open_rel) = low.find("<tool_call>") else { break };
        let Some(close_rel) = low.find("</tool_call>") else { break };
        if close_rel + "</tool_call>".len() <= open_rel {
            break;
        }
        let open = floor_char_boundary(&content, open_rel);
        let close = floor_char_boundary(&content, close_rel);
        let end = floor_char_boundary(&content, (close + "</tool_call>".len()).min(content.len()));
        if open >= end {
            break;
        }
        content.drain(open..end);
    }
    let trimmed_end = floor_char_boundary(content.trim_end(), content.trim_end().len());
    content.truncate(trimmed_end);
    g.content = content;
}

/// v5.2.1: anti-loop detection constants for streaming thinking output (the
/// repetition-trap detector).
pub const LOOP_DETECTION_WINDOW: usize = 500;
pub const LOOP_DETECTION_MIN_CYCLE: usize = 3;
pub const LOOP_DETECTION_MAX_CYCLE: usize = 200;
pub const LOOP_DETECTION_THRESHOLD: f64 = 0.75;
/// Cooldown between repeat alerts for the SAME ongoing loop episode.
pub const LOOP_DETECTION_COOLDOWN_SECS: f64 = 20.0;
/// System notice prepended to the NEXT LLM request when thinking was detected
/// looping mid-turn (hidden restart — never rendered in the UI).
pub const LOOP_RESTART_NOTICE: &str = "[LOOP-RECOVERY NOTICE] Your previous response detected that your thinking output had entered a repetition loop (the same phrase/cycle repeated many times within the last few hundred characters). Do NOT resume that line of thought: restate the current task state in one or two fresh sentences, then proceed directly with a concrete next step (a tool call or a concise answer). Never repeat text you already produced.";

/// Result of a confident repetition scan over the rolling thinking window.
#[derive(Debug, Clone)]
pub struct LoopScanInfo {
    pub cycle: usize,
    pub repeats: usize,
    pub coverage: f64,
    pub phases: usize,
    pub confidence: f64,
    pub sample: String,
}

/// v5.2.1: client-side dynamic-programming repetition detector for thinking
/// deltas.
///
/// Keeps a rolling window of the last LOOP_DETECTION_WINDOW thought characters
/// and, after each feed, scans every period p (3..=min(max_cycle, n/3)) for
/// the longest run of byte-identical p-sized blocks ending at the window tail:
///
///   * coverage   = (run+1)*p / n — how much of the recent window the
///                  repetition explains;
///   * phases     = number of independent phase offsets (0..p-1) whose
///                  characters are ALL identical across the covered span —
///                  guards against false positives on legitimately repetitive
///                  text (tables, code lists) where only one alignment lines up;
///   * confidence = coverage * phase_bonus, capped at 1.0 (1 phase -> 0.8,
///                  2 -> 0.9, 3+ -> 1.0).
///
/// Confidence >= LOOP_DETECTION_THRESHOLD reports a loop episode. One report
/// per episode, with cooldown-gated re-alerts while the loop continues.
pub struct ThinkingLoopDetector {
    window: usize,
    threshold: f64,
    cooldown: Duration,
    min_cycle: usize,
    max_cycle: usize,
    buf: String,
    last_report: Option<Instant>,
    episodes: u32,
}

impl ThinkingLoopDetector {
    pub fn new() -> Self {
        Self {
            window: LOOP_DETECTION_WINDOW,
            threshold: LOOP_DETECTION_THRESHOLD,
            cooldown: Duration::from_secs_f64(LOOP_DETECTION_COOLDOWN_SECS),
            min_cycle: LOOP_DETECTION_MIN_CYCLE,
            max_cycle: LOOP_DETECTION_MAX_CYCLE,
            buf: String::new(),
            last_report: None,
            episodes: 0,
        }
    }

    /// Append a thought delta, trimming the rolling window to `window` chars.
    pub fn feed(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.buf.push_str(delta);
        if self.buf.len() > self.window {
            // Keep only the tail; clip at a char boundary so UTF-8 stays valid.
            let cut = self.buf.len() - self.window;
            let cut = floor_char_boundary(&self.buf, cut);
            self.buf.drain(..cut);
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.last_report = None;
        self.episodes = 0;
    }

    /// Scan the current window; returns Some(info) on a confident repetition
    /// (cooldown-gated per episode), None otherwise.
    pub fn scan(&mut self) -> Option<LoopScanInfo> {
        let text = self.buf.as_str();
        let n = text.len();
        let max_p = self.max_cycle.min(n / 3);
        if n < self.min_cycle * 3 || max_p < self.min_cycle {
            return None;
        }
        let bytes = text.as_bytes();
        let mut best: Option<LoopScanInfo> = None;
        // Search periods shortest-first: the classic repetition trap is a small
        // cycle. For each period p, walk backwards in p-sized blocks from the
        // tail counting consecutive byte-identical blocks; longest run wins.
        for p in self.min_cycle..=max_p {
            let tail = &bytes[n - p..];
            let mut run = 0usize;
            let mut i = n as isize - 2 * p as isize;
            while i >= 0 {
                let start = i as usize;
                if &bytes[start..start + p] == tail {
                    run += 1;
                    i -= p as isize;
                } else {
                    break;
                }
            }
            if run < 1 {
                continue;
            }
            let covered = (run + 1) * p;
            let coverage = covered as f64 / n as f64;
            // Independent phase agreement across the covered span.
            let span_start = (i as isize + p as isize).max(0) as usize;
            let body = &bytes[span_start..span_start + covered];
            let mut phases = 0usize;
            for o in 0..p {
                let seg = &body[o.min(body.len())..];
                if seg.len() < 2 {
                    continue;
                }
                let first = seg[0];
                if seg.iter().step_by(p).all(|&c| c == first) {
                    phases += 1;
                }
            }
            let phase_bonus = if phases <= 1 {
                0.8
            } else if phases == 2 {
                0.9
            } else {
                1.0
            };
            let confidence = (coverage * phase_bonus).min(1.0);
            let cand = LoopScanInfo {
                cycle: p,
                repeats: run + 1,
                coverage: (coverage * 1000.0).round() / 1000.0,
                phases,
                confidence: (confidence * 1000.0).round() / 1000.0,
                sample: text[n - p..].chars().take(80).collect(),
            };
            let better = match &best {
                None => true,
                Some(b) => cand.confidence > b.confidence,
            };
            if better {
                best = Some(cand);
            }
        }
        let best = best?;
        if best.confidence < self.threshold {
            return None;
        }
        if let Some(last) = self.last_report {
            if last.elapsed() < self.cooldown {
                return None;
            }
        }
        self.episodes += 1;
        self.last_report = Some(Instant::now());
        Some(best)
    }
}

impl Default for ThinkingLoopDetector {
    fn default() -> Self {
        Self::new()
    }
}


struct StreamStepMetaCtx {
    enabled: bool,
    allow_ai_title: bool,
    meta_from_llm: bool,
}

/// Stateful zero-latency stream prefix filter for `[[CHAT_TITLE: ...]]` and `[[CHAT_META: title="..." ...]]`.
pub struct StreamMetaParser {
    enabled: bool,
    decided: bool,
    buf: String,
}

impl StreamMetaParser {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            decided: !enabled,
            buf: String::new(),
        }
    }

    /// Push a streamed text delta. Returns `(Some((title, summary)), visible_text)` once
    /// a leading `[[CHAT_TITLE:...]]` or `[[CHAT_META:...]]` tag completes, or `(None, visible_text)`.
    pub fn push(&mut self, delta: &str) -> (Option<(String, String)>, String) {
        if !self.enabled || self.decided {
            return (None, delta.to_string());
        }
        self.buf.push_str(delta);
        let trimmed = self.buf.trim_start();
        if trimmed.is_empty() {
            if self.buf.len() >= 24 {
                self.decided = true;
                return (None, std::mem::take(&mut self.buf));
            }
            return (None, String::new());
        }
        const P_TITLE: &str = "[[chat_title:";
        const P_META: &str = "[[chat_meta:";
        let low_head: String = trimmed
            .chars()
            .take(P_TITLE.len())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let matched_prefix = if low_head.starts_with(P_TITLE) {
            Some(P_TITLE)
        } else if low_head.starts_with(P_META) {
            Some(P_META)
        } else {
            None
        };
        let Some(prefix) = matched_prefix else {
            let could_match = P_TITLE.starts_with(&low_head) || P_META.starts_with(&low_head);
            if could_match && self.buf.len() < 48 {
                return (None, String::new());
            }
            self.decided = true;
            return (None, std::mem::take(&mut self.buf));
        };
        let prefix_byte_len: usize = trimmed.chars().take(prefix.len()).map(|c| c.len_utf8()).sum();
        if let Some(rel_end) = trimmed[prefix_byte_len..].find("]]") {
            let inner = &trimmed[prefix_byte_len..prefix_byte_len + rel_end];
            let parsed = if prefix == P_TITLE {
                (format_clean_chat_title(inner), String::new())
            } else {
                let (t, _) = parse_chat_meta_tag(inner);
                (format_clean_chat_title(&t), String::new())
            };
            let after = &trimmed[prefix_byte_len + rel_end + 2..];
            let visible = after.trim_start_matches(['\r', '\n']).to_string();
            self.buf.clear();
            self.decided = true;
            return (Some(parsed), visible);
        }
        if self.buf.len() > 280 {
            self.decided = true;
            return (None, std::mem::take(&mut self.buf));
        }
        (None, String::new())
    }

    pub fn finish(&mut self) -> String {
        if self.buf.is_empty() {
            String::new()
        } else {
            self.decided = true;
            std::mem::take(&mut self.buf)
        }
    }
}

/// v5.3.8: defense-in-depth removal of leaked `[[CHAT_TITLE: ...]]` /
/// `[[CHAT_META: ...]]` tags from COMPLETE assistant text (one-shot summaries,
/// compaction digests, final persisted content). The streaming
/// [`StreamMetaParser`] already strips the tag as it arrives; this catches the
/// rare paths where a raw tag ends up in final text (e.g. a model that emits
/// the header twice, or non-streamed completions), so it can never leak into
/// chat bubbles or push notifications.
///
/// Rules:
/// - A tag at the very start (after whitespace) with a `]]` terminator is
///   removed along with the following newlines.
/// - Any further complete tag anywhere in the text is removed too.
/// - Unterminated / malformed tags are left untouched (never eat real prose).
pub fn strip_chat_meta_tags(raw: &str) -> String {
    let low_all = raw.to_ascii_lowercase();
    if !low_all.contains("[[chat_title") && !low_all.contains("[[chat_meta") {
        return raw.to_string();
    }
    let b = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < b.len() {
        // Find the next complete tag at or after position i.
        let low = raw[i..].to_ascii_lowercase();
        let (plen, tag_end_rel) = if let Some(p) = low.find("[[chat_title") {
            let p2 = low.find("[[chat_meta");
            if let Some(m) = p2 {
                if m < p { (11usize, m) } else { (12usize, p) }
            } else { (12usize, p) }
        } else if let Some(m) = low.find("[[chat_meta") {
            (11usize, m)
        } else {
            out.push_str(&raw[i..]);
            return out;
        };
        let Some(rel_close) = low[tag_end_rel + plen..].find("]]") else {
            // Unterminated tag: keep the remainder verbatim rather than eat prose.
            out.push_str(&raw[i..]);
            return out;
        };
        let tag_start = i + tag_end_rel;
        let tag_close_end = i + tag_end_rel + plen + rel_close + 2;
        // Leading tag (only whitespace before it): drop the whitespace before
        // AND after the tag so the message starts cleanly with its content.
        let only_ws_before = raw[i..tag_start].bytes().all(|c| matches!(c, b'\r' | b'\n' | b' ' | b'\t'));
        if only_ws_before {
            let mut k = tag_close_end;
            while k < b.len() && matches!(b[k], b'\r' | b'\n' | b' ' | b'\t') {
                k += 1;
            }
            i = k;
        } else {
            out.push_str(&raw[i..tag_start]);
            i = tag_close_end;
        }
    }
    out
}

pub fn format_clean_chat_title(raw: &str) -> String {
    let mut s = clean_push_text(raw, 80);
    let low = s.to_ascii_lowercase();
    if let Some(rest) = low
        .strip_prefix("title:")
        .or_else(|| low.strip_prefix("chat title:"))
    {
        let off = s.len() - rest.len();
        s = s[off..].trim().to_string();
    }
    s = s
        .trim_matches(['"', '\'', '`', '*', '_', '-', ' '])
        .trim_end_matches(['.', ':', ';', '!', '?'])
        .trim()
        .to_string();
    if s.is_empty() {
        return String::new();
    }

    let formatted: Vec<String> = s
        .split_whitespace()
        .map(|w| {
            let lower = w.to_ascii_lowercase();
            match lower.as_str() {
                "ffmpeg" => return "FFmpeg".to_string(),
                "docker" => return "Docker".to_string(),
                "sqlite" => return "SQLite".to_string(),
                "github" => return "GitHub".to_string(),
                "openai" => return "OpenAI".to_string(),
                "rocm" => return "ROCm".to_string(),
                "gpu" | "cpu" | "ram" | "vram" | "api" | "ssh" | "cli" | "ui" | "ux" | "sse"
                | "mcp" | "llm" | "ai" | "sql" | "json" | "yaml" | "toml" | "html" | "css"
                | "js" | "ts" | "http" | "https" | "dns" | "tls" | "ssl" | "os" | "cuda"
                | "gguf" => return lower.to_ascii_uppercase(),
                _ => {}
            }
            // Preserve intentional mixed/uppercase technical identifiers like "Sportarr", "llama.cpp", "iOS"
            let has_inner_upper = w.chars().skip(1).any(|c| c.is_ascii_uppercase());
            if has_inner_upper {
                return w.to_string();
            }
            let mut chars = w.chars();
            match chars.next() {
                Some(first) if first.is_ascii_lowercase() => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                _ => w.to_string(),
            }
        })
        .collect();

    let joined = formatted.join(" ");
    if joined.chars().count() <= 56 {
        return joined;
    }
    let mut out = String::new();
    for word in formatted {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len > 56 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word);
    }
    if out.is_empty() {
        truncate_chars(&joined, 56)
    } else {
        out
    }
}

pub fn parse_chat_meta_tag(raw: &str) -> (String, String) {
    let mut title = String::new();
    let mut summary = String::new();
    let extract_val = |s: &str| -> String {
        let t = s.trim();
        let unq = if ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
            && t.len() >= 2
        {
            &t[1..t.len() - 1]
        } else {
            t
        };
        clean_push_text(unq, 140)
    };
    for part in raw.split('|') {
        let p = part.trim();
        let low = p.to_ascii_lowercase();
        if let Some(rest) = low.strip_prefix("title=").or_else(|| low.strip_prefix("title:")) {
            let offset = p.len() - rest.len();
            title = clean_push_text(&extract_val(&p[offset..]), 56);
        } else if let Some(rest) = low.strip_prefix("summary=").or_else(|| low.strip_prefix("summary:")) {
            let offset = p.len() - rest.len();
            summary = extract_val(&p[offset..]);
        }
    }
    (title, summary)
}

pub fn draft_tool_action_summary(prompt: &str, tool_call: &Value) -> String {
    let fname = tool_call["function"]["name"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let args: Value = serde_json::from_str(
        tool_call["function"]["arguments"].as_str().unwrap_or("{}"),
    )
    .unwrap_or_else(|_| json!({}));
    let target = ["Path", "path", "file_path", "DirectoryPath", "SearchPath", "CommandLine", "command", "Query", "query"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim();
    let short_target = target
        .rsplit('/')
        .next()
        .unwrap_or(target)
        .trim();
    let action = match fname.as_str() {
        "read_file" | "view_file" if !short_target.is_empty() => format!("Inspecting {short_target}"),
        "edit_file" | "replace_file_content" if !short_target.is_empty() => format!("Updating {short_target}"),
        "create_file" | "write_file" | "write_to_file" if !short_target.is_empty() => format!("Writing {short_target}"),
        "run_command" if !target.is_empty() => format!("Running {}", clean_push_text(target, 64)),
        "grep_search" | "search_directory" | "find_file" | "find_by_name" | "list_dir" | "list_directory" => {
            if !short_target.is_empty() {
                format!("Searching {short_target}")
            } else {
                "Scanning workspace files".to_string()
            }
        }
        _ => String::new(),
    };
    let p_clean = clean_push_text(prompt, 72);
    if action.is_empty() {
        p_clean
    } else if p_clean.is_empty() {
        action
    } else {
        clean_push_text(&format!("{action} — {p_clean}"), 120)
    }
}

pub fn read_last_usage() -> Option<(u64, Value)> {
    let path = usage_log_path();
    let meta = std::fs::metadata(&path).ok()?;
    let bytes = std::fs::read(&path).ok()?;
    let start = bytes.len().saturating_sub(8192);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let last_line = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let val = serde_json::from_str::<Value>(last_line).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((mtime, val))
}

/// Rough char cost of one DB message as rendered by the resume-history formatter
/// (role header + full tool lines + content). Mirrors `build_resume_history_capped`
/// so the cap arithmetic and the final selection agree.
fn estimate_msg_chars(m: &Value) -> usize {
    let mut n = 12; // "### USER" / "### ASSISTANT" + newline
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

/// v5.3.3: build the preservation-tiered digest of the compacted middle section
/// (pure function, unit-testable). Mirrors the agy CLI's compacted-history
/// layout: USER_MESSAGES verbatim, assistant text condensed, tool outputs
/// omitted to one-line action-log markers.
///  - user messages: VERBATIM (the user's own words are the requirements),
///    except framework-injected context wrappers which get one line
///  - assistant messages: first 500 chars (task state, decisions, errors)
///  - tool results: one-line result marker only (the bulk to omit)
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
                    // Framework-injected context, not the user's own words —
                    // one line is enough; the pinned root carries the real ask.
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
                // Tool OUTPUT is the bulk being omitted (agy CLI parity):
                // record only that a result came back, plus its size so the
                // checkpoint knows the output existed without carrying it.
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

/// v5.3.3: rebuild the message array after a mid-turn compaction (pure
/// function, unit-testable). The system prompt and the pinned initial user
/// request are ALWAYS preserved verbatim at the head; the compacted middle is
/// replaced by the snapshot + ack; the tail is re-attached with the v5.0.8
/// orphaned-tool-result guard.
pub fn rebuild_compacted_messages(
    messages: &mut Vec<Value>,
    sys: &Value,
    root: Option<&Value>,
    summary: &str,
    tail: &[Value],
) {
    messages.clear();
    messages.push(sys.clone());
    // v5.3.3: the pinned initial user request survives EVERY compaction,
    // verbatim, exactly like the agy CLI's INITIAL_USER_REQUEST preservation.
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
    // v5.0.8: the synthetic assistant ack above has no `tool_calls`, so the tail must
    // not begin with orphaned `tool` results; if sliding didn't fully clear them,
    // re-attach them under a synthetic assistant message instead of dropping them.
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

/// v5.1.2 cold-resume variant: `cold_start_cap_tokens` (0 = disabled) additionally
/// clamps the replayed transcript to a fraction of the UI-set compaction limit,
/// so resuming a large, already-compacted conversation never exceeds context on
/// the first upstream request. The cap only ever trims OLDER messages — the
/// compacted-state snapshot and everything after it always survive.
/// v5.3.3 (agy-CLI parity): the cap NEVER trims the conversation's root
/// (first) user request — it is pinned at the head of the replay verbatim,
/// like the CLI's INITIAL_USER_REQUEST preservation — and when the tail alone
/// overflows the cap, USER messages are preferred for retention over assistant
/// filler/tool-heavy messages (the user's own words are the requirements).
pub fn build_resume_history_capped(
    db: &Database,
    cid: &str,
    exclude_ids: &HashSet<String>,
    token_budget: usize,
    compact_digest: bool,
    cold_start_cap_tokens: usize,
) -> (String, usize, usize) {
    // v5.1.2: the cold-start cap applies whenever the caller supplies a positive
    // cap; it clamps the replayed transcript to a fraction of the UI-set
    // compaction limit so resuming a large, already-compacted conversation never
    // exceeds context on the first upstream request.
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

    // v5.3.3: pin the root (first) user request. The caller normally excludes it
    // (it is pinned as a first-class message in the turn payload), but when it
    // IS in scope (push-summary / compact-digest callers) it must survive the
    // cap verbatim — never summarized, never dropped.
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
        // Nothing but the (excluded/pinned) root: still emit it so the replay is
        // never silently empty when a root request exists.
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

    // v5.3.3: uncapped replays re-insert the pinned root at the head (it was
    // removed above so the cap arithmetic can account for it separately). In
    // the capped path the trimmed rebuild below places it explicitly.
    if !capped {
        if let Some(rm) = root_msg.clone() {
            msgs.insert(0, rm);
        }
    }

    // v5.1.2: cold-start cap — keep the most recent messages that fit the cap while
    // ALWAYS preserving the compacted-state snapshot (index 0 after the anchor
    // splice above) when present, so resumed sessions never lose their compressed
    // state. Older pre-snapshot messages are dropped as far back as the cap allows.
    // v5.3.3: the pinned root request is unconditionally kept at the head, and
    // when the tail alone overflows the cap, USER messages outrank assistant
    // filler/tool-heavy messages for retention (agy CLI USER_MESSAGES parity).
    if capped {
        const CHARS_PER_TOK: f64 = 3.3;
        // Reserve room for the fixed resume wrapper (~250 chars) + join
        // separators so the FINAL estimated token count stays under the cap.
        let cap_chars = (((effective_budget as f64) * CHARS_PER_TOK) as usize).saturating_sub(420);
        let anchor_present = msgs.len() > 1
            && msgs[0]["role"].as_str() == Some("assistant")
            && msgs[0]["content"]
                .as_str()
                .unwrap_or("")
                .starts_with("[COMPACTED STATE SNAPSHOT]");
        // v5.3.3: reserve the root block's size so the pinned request always fits
        // (it counts against the same budget the tail walk uses).
        let mut used = 0usize;
        if let Some(ref rm) = root_msg {
            used += estimate_msg_chars(rm) + 4;
        }
        if anchor_present {
            used += estimate_msg_chars(&msgs[0]) + 4;
        }
        // Walk the tail (newest first) and count how many post-snapshot messages
        // fit inside the cap (the snapshot at index 0 and the pinned root, when
        // present, are unconditionally kept).
        // v5.4.0: slice off index 0 BEFORE reversing — `.iter().rev().skip(1)`
        // previously skipped the NEWEST message instead of the anchor at index 0!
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
        // Rebuild explicitly: keep the pinned root + the snapshot (index 0) plus
        // the newest kept_tail messages, or simply the newest kept_tail messages
        // when there is no snapshot. (An earlier drop_count formulation was off
        // by one and could push the snapshot past the selection budget.)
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
        // v5.3.3: user-message preference pass — if the contiguous tail left
        // room on the table, keep older USER messages (the user's own words)
        // from the dropped region, newest-first until the room is exhausted
        // (agy CLI USER_MESSAGES parity). They are re-inserted chronologically
        // immediately before the kept tail. Only ever ADDS messages.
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
                extra.reverse(); // chronological order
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
    // v5.1.2: in cold-start cap mode the caller's cap IS the authority — the
    // legacy 4000-char floor must not inflate the budget past it (which would
    // let the selection clip drop the compacted-state snapshot again).
    let max_chars = if capped {
        (((effective_budget as f64) * chars_per_tok) as usize).saturating_sub(420)
    } else {
        ((effective_budget as f64) * chars_per_tok).round().max(4000.0) as usize
    };
    // The anchor snapshot (index 0 after the splice above) is preserved through
    // the cap; when the tail alone would still overflow, it is the block that
    // gets clipped — from its END, keeping the newest content closest to the
    // snapshot marker.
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
                    // v5.1.0: full tool-call transcript replay — no per-field caps.
                    // Prior chat/tool-call content must stay verbatim so the LLM
                    // engine's KV/prompt-cache prefix remains stable.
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
                    // Degenerate: the snapshot block alone exceeds the budget.
                    // Clip from the END of the block so the snapshot marker and
                    // the newest summarized content survive.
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

/// v5.3.9: build the push-summary bookkeeping transcript. The main turn's own
/// final message array IS the prefix — replaying it verbatim (plus the final
/// assistant reply, which the loop never pushes on natural completion, plus
/// the bookkeeping ask) lets the engine reuse the KV the turn just computed
/// instead of re-evaluating the whole context from scratch. Pure function
/// (unit-testable): returns an empty vec when there is no transcript.
pub fn build_bookkeeping_messages(turn_messages: &[Value], final_reply: &str) -> Vec<Value> {
    if turn_messages.is_empty() {
        return Vec::new();
    }
    let mut out = turn_messages.to_vec();
    let trimmed = final_reply.trim();
    // Append the final assistant reply when it is not already the transcript's
    // last assistant message (natural-completion steps are never pushed into
    // `messages`, so this is the normal case).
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

/// v5.4.0: determine whether `m` (at index 1 of `messages`) is the pinned root
/// user request that must survive mid-turn compaction verbatim. Accepts both
/// `<initial_user_request>`-wrapped roots (cold resume) and raw Turn-1 user
/// prompts (warm multi-turn continuation), while rejecting framework wrappers.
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

/// v5.4.0: strip any trailing dangling `assistant` message carrying `tool_calls`
/// with no subsequent `tool` results (defensive guard against an interrupted or
/// crashed turn leaving an invalid OpenAI message sequence).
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

/// v5.4.0: build a warm continuation message array from the previous turn's
/// canonical `live_transcript` by preserving the entire prefix byte-for-byte
/// (only updating `messages[0]` if `system_prompt` actually changed) and
/// appending `new_prompt`. Returns `None` if `prior_transcript` is empty or
/// invalid so the caller falls back to cold DB reconstruction.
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

/// v5.4.0: build the OpenAI-compatible request payload for in-context push
/// bookkeeping so its rendered prompt prefix is 100% byte-identical to
/// `stream_openai_step`: includes the exact same `tools` + `tool_choice: "auto"`
/// and omits `reasoning_effort` / `chat_template_kwargs` overrides that would
/// mutate the Jinja system prompt and evict the main turn's KV cache.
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

pub fn strip_thinking_blocks(raw: &str) -> String {
    // v5.3.5: single lowercase pass + one linear walk (the old loop re-lowercased
    // the whole remainder per block — O(n^2) on long streamed completions).
    // to_ascii_lowercase preserves byte length, so `low` indexes align with `raw`.
    let low = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < low.len() {
        if low[i..].starts_with("<think>") {
            match low[i + 7..].find("</think>") {
                Some(rel) => i = i + 7 + rel + 8,
                None => break, // unclosed block: drop the tail
            }
            continue;
        }
        match low[i..].find("<think>") {
            Some(rel) => {
                out.push_str(&raw[i..i + rel]);
                i += rel;
            }
            None => {
                out.push_str(&raw[i..]);
                break;
            }
        }
    }
    out.trim().to_string()
}

pub fn clean_push_text(raw: &str, max_len: usize) -> String {
    let stripped = strip_thinking_blocks(&strip_chat_meta_tags(raw));
    let joined = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if trimmed.chars().count() <= max_len {
        return trimmed.to_string();
    }
    let mut s = truncate_chars(trimmed, max_len.saturating_sub(1));
    s.push('…');
    s
}

pub fn fallback_push_summary(reply_text: &str) -> String {
    let stripped = strip_thinking_blocks(reply_text);
    // Pick the first clean non-heading prose line when LLM summary is unavailable
    let plain_lines: Vec<String> = stripped
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches(['#', '*', '-', '>', ' '])
                .replace("**", "")
                .replace('`', "")
        })
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .collect();
    let cleaned = clean_push_text(&plain_lines.join(" "), 130);
    if cleaned.is_empty() {
        "Task completed.".to_string()
    } else {
        cleaned
    }
}

pub fn conversation_summary_transcript(
    messages: &[Value],
    max_msgs: usize,
    per_msg: usize,
) -> String {
    let start = messages.len().saturating_sub(max_msgs);
    messages[start..]
        .iter()
        .filter_map(|m| {
            let role = m["role"].as_str().unwrap_or("user").to_ascii_uppercase();
            let text = m["content"].as_str().unwrap_or("").trim();
            if text.is_empty() {
                None
            } else {
                Some(format!("{role}: {}", truncate_chars(text, per_msg)))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_title_and_summary(raw: &str) -> (String, String) {
    let raw = strip_chat_meta_tags(raw);
    let mut title = String::new();
    let mut summary = String::new();
    for line in raw.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if low.starts_with("title:") {
            title = format_clean_chat_title(&t[6..]);
        } else if low.starts_with("summary:") {
            summary = clean_push_text(&t[8..], 140);
        }
    }
    if title.is_empty() {
        if let Some(first_non_empty) = raw.lines().map(str::trim).find(|l| !l.is_empty()) {
            title = format_clean_chat_title(first_non_empty);
        }
    }
    (title, summary)
}

pub fn fallback_conversation_summary(conv: &Value, messages: &[Value]) -> String {
    for m in messages.iter().rev() {
        let c = m["content"].as_str().unwrap_or("").trim();
        if !c.is_empty() {
            return clean_push_text(c, 120);
        }
    }
    clean_push_text(conv["title"].as_str().unwrap_or("Conversation"), 120)
}

pub fn format_sse(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {}\n\n", data)
}
