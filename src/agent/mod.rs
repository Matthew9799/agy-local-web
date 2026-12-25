//! Agent runtime, LiveTurn SSE pubsub, native OpenAI & Gemini tool-calling loops, approvals, subagents, compaction, and summaries.

mod live_turn;
mod llm;
mod loop_detector;
mod prompt;
mod runner;
mod runner_approvals;
mod runner_bg;
mod runner_common;
mod runner_context;
mod runner_exec;
mod runner_recovery;
mod runner_state;
mod sanitize;
mod subagents;
mod summaries;
mod transcript;
mod workflows_bridge;

pub mod context_hygiene;
pub mod kv_diag;

pub use context_hygiene::{
    build_reflection_prompt, clear_stale_tool_results, parse_reflection_reply, reflection_enabled,
    store_reflection_note, CLEAR_KEEP_RECENT, CLEAR_MIN_CHARS,
};

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::db::Database;
use crate::tools::ShellPool;
use crate::util::now_ts;

pub use live_turn::{LiveTurn, LiveTurnOverlay, PendingApproval, PendingQuestion};

pub type SubagentCancelEntry = (Arc<AtomicBool>, Arc<Notify>);
pub use llm::get_gemini_api_key;
pub use llm::{apply_reasoning_opts, resolve_reasoning_opts, ReasoningRequestOpts};
pub use loop_detector::{
    loop_detection_enabled, loop_detection_enabled_for, LoopScanInfo, ThinkingLoopDetector,
    LOOP_DETECTION_COOLDOWN_SECS, LOOP_DETECTION_MAX_CYCLE, LOOP_DETECTION_MIN_CYCLE,
    LOOP_DETECTION_THRESHOLD, LOOP_DETECTION_WINDOW, LOOP_RESTART_NOTICE, LOOP_SCAN_INTERVAL_CHARS,
    LOOP_SENTENCE_REPEATS, LOOP_SENTENCE_SIMILARITY,
};
pub use prompt::{
    build_golden_system_prompt, build_golden_system_prompt_for,
    build_golden_system_prompt_with_mcp, build_static_prefix_for_db, default_compaction_threshold,
    detect_prompt_profile, max_llm_tool_output_chars, max_resume_note_chars, PromptBuildOptions,
    PromptProfile, COMPACTION_ANCHOR_NOTE, COMPACTION_PROTOCOL, COMPACT_MARKER,
    INITIAL_REQUEST_MARKER,
};
pub use runner_common::tool_blocking_semaphore;
pub use sanitize::{
    cap_llm_tool_output, clean_push_text, contains_leaked_meta_tag, contains_leaked_tool_markup,
    floor_char_boundary, format_clean_chat_title, format_harness_notice, neutralize_harness_tags,
    neutralize_user_harness_tags, parse_chat_meta_tag, strip_chat_meta_tags,
    strip_complete_leaked_calls_from_turn, strip_leaked_atem_outside_fences,
    strip_leaked_tool_call_from_turn, strip_thinking_blocks, wrap_untrusted_output,
    wrap_untrusted_output_with_nonce, StreamMetaParser,
};
pub use summaries::{
    conversation_summary_transcript, draft_tool_action_summary, fallback_conversation_summary,
    fallback_push_summary, format_sse, parse_title_and_summary, read_last_usage,
};
pub use transcript::{
    build_bookkeeping_messages, build_bookkeeping_request_body, build_compaction_digest,
    build_resume_history, build_resume_history_capped, extract_preserved_user_messages,
    format_compacted_snapshot_body, is_framework_injected_user_message, is_pinned_root_message,
    prepare_continuation_messages, rebuild_compacted_messages,
    rebuild_compacted_messages_with_users, sanitize_live_transcript,
};

pub struct AgentManager {
    pub db: Arc<Database>,
    pub http: reqwest::Client,
    pub shell_pool: ShellPool,
    pub(super) turns: Mutex<HashMap<String, Arc<Mutex<LiveTurn>>>>,
    pub(super) turn_gens: Mutex<HashMap<String, u64>>,
    pub(super) queues: Mutex<HashMap<String, VecDeque<(String, bool)>>>,
    pub(super) approvals: Mutex<HashMap<String, PendingApproval>>,
    pub(super) pending_questions: Mutex<HashMap<String, PendingQuestion>>,
    pub(super) subagent_tasks: Mutex<HashMap<String, JoinHandle<()>>>,
    pub(super) subagent_cancels: Mutex<HashMap<String, SubagentCancelEntry>>,
    pub(super) single_slot_subagent_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) held_subagent_locks: Mutex<HashSet<String>>,
    pub(super) subagent_running_count: AtomicUsize,
    pub(super) subagent_slot_notify: Arc<Notify>,
    pub(super) workflows_running: Mutex<HashSet<String>>,
    pub(super) workflows_cancelled: Mutex<HashSet<String>>,
    pub(super) term_lru: Mutex<HashMap<String, String>>,
    /// v5.3.7: conversation -> timestamp the turn was first observed `done`,
    /// used by sweep_finished_turns() to evict finished LiveTurns after a
    /// retention window.
    pub(super) turn_done_since: Mutex<HashMap<String, f64>>,
    /// v5.10.10 (audit F1): pending-cancel tombstones for Stop clicks that
    /// landed before the `LiveTurn` was inserted (Stop is clickable as soon
    /// as `setStreamingUi(true)` runs, which precedes the `/chat` fetch).
    /// `cancel_turn` records a short-lived tombstone only when no unfinished
    /// turn exists; `start_or_queue` consumes it and self-cancels the new
    /// turn. TTL bounds the window so a stray cancel cannot poison a later
    /// message sent after the user already moved on.
    pub(super) cancel_tombstones: Mutex<HashMap<String, f64>>,
    pub(super) last_activity_ts: Mutex<f64>,
    pub(super) last_active_cid: Mutex<String>,
    pub(super) active_turns: Mutex<usize>,
    /// v5.1.3: counts in-flight one-shot / bookkeeping LLM helpers so Strata
    /// ensure_loaded skips slot-resetting probes while helpers run.
    pub(super) helper_llm_inflight: AtomicUsize,
    /// v5.4.0: per-conversation canonical OpenAI message transcript for warm
    /// KV-prefix reuse.
    pub(super) live_transcripts: Mutex<HashMap<String, Vec<Value>>>,
    /// v5.4.0: per-conversation async lock serializing turn execution and
    /// post-turn bookkeeping.
    pub(super) conv_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AgentManager {
    pub fn new(db: Arc<Database>) -> Self {
        // Use connect_timeout instead of a fixed whole-request timeout so large 60k-100k+
        // token prefill and long multi-minute streams are governed by per-chunk idle timeouts.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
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
            pending_questions: Mutex::new(HashMap::new()),
            subagent_tasks: Mutex::new(HashMap::new()),
            subagent_cancels: Mutex::new(HashMap::new()),
            single_slot_subagent_lock: Arc::new(tokio::sync::Mutex::new(())),
            held_subagent_locks: Mutex::new(HashSet::new()),
            subagent_running_count: AtomicUsize::new(0),
            subagent_slot_notify: Arc::new(Notify::new()),
            workflows_running: Mutex::new(HashSet::new()),
            workflows_cancelled: Mutex::new(HashSet::new()),
            term_lru: Mutex::new(HashMap::new()),
            turn_done_since: Mutex::new(HashMap::new()),
            cancel_tombstones: Mutex::new(HashMap::new()),
            last_activity_ts: Mutex::new(now_ts()),
            last_active_cid: Mutex::new(String::new()),
            active_turns: Mutex::new(0),
            helper_llm_inflight: AtomicUsize::new(0),
            live_transcripts: Mutex::new(HashMap::new()),
            conv_locks: Mutex::new(HashMap::new()),
        }
    }

    /// Global concurrent chat-turn ceiling (`AGY_MAX_CONCURRENT_TURNS`,
    /// default 12, range 1..=64). Prevents a burst of parallel chats from
    /// exhausting blocking workers or upstream LLM slots while still letting
    /// queued steer messages append to already-running conversations.
    pub fn max_concurrent_turns() -> usize {
        std::env::var("AGY_MAX_CONCURRENT_TURNS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| (1..=64).contains(n))
            .unwrap_or(12)
    }
}
