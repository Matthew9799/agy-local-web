//! Conversation turn orchestration: queuing, the multi-step tool loop, and
//! live-turn lifecycle.
//!
//! v5.6.2 module split: pure heuristics/recovery live in `runner_recovery`,
//! the shared turn context + classifiers in `runner_common`, cold-start
//! assembly in `runner_context`, background-command tracking in `runner_bg`,
//! and approvals/tool execution/file-change bookkeeping in `runner_approvals`.
//! This file keeps only the `AgentManager` turn lifecycle and the step loop.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::backups;
use crate::config::{get_default_workspace, load_config_cached};
use crate::providers::{
    clean_model_display_name, get_internal_proxy_base_url, get_provider_upstream,
};
use crate::tools::{
    builtin_tool_schemas, detect_leaked_tool_call, extract_leaked_tool_calls, finalize_steps,
    format_plan_status, is_complete_step_status, is_file_modify_tool, needs_approval,
    truncate_chars, PreShellFileState, TurnShellScope,
};
use crate::util::{lock_unpoison, now_ts};

use super::context_hygiene;
use super::live_turn::{wait_turn_cancel, LiveTurn, LiveTurnOverlay};
use super::llm::{StepOutcome, StreamStepMetaCtx};
use super::prompt::{COMPACTION_PROTOCOL, COMPACT_MARKER};
use super::runner_approvals::ActiveTurnGuard;
use super::runner_common::{
    is_parallel_read_fs_tool, is_plan_bookkeeping_tool, is_tool_error_output,
    parse_subagent_call_args, ToolStepTrack, TurnRunCtx, MAX_TERM_LRU,
};
use super::runner_context::plan_cold_start;
use super::runner_recovery::{is_context_overflow_error, is_dangling_colon_text, TurnLoopState};
use super::sanitize::{
    clean_push_text, contains_leaked_meta_tag, strip_chat_meta_tags,
    strip_complete_leaked_calls_from_turn, strip_leaked_tool_call_from_turn,
};
use super::transcript::{
    estimate_messages_tokens, prepare_continuation_messages, sanitize_live_transcript,
};
use super::AgentManager;

const MAX_CONV_LOCKS: usize = 512;
pub(super) const MAX_LIVE_TRANSCRIPTS: usize = 128;
const MAX_TURN_GENS: usize = 1024;
const MAX_WF_CANCELLED: usize = 256;
const MAX_RETAINED_FINISHED_TURNS: usize = 128;
const MAX_TURN_STEPS: Option<u32> = None;
const DONE_HISTORY_CAP: usize = 64;

/// RAII safety net for `execute_single_turn`: if the turn future panics or is
/// dropped unexpectedly before reaching a terminal path, mark `done = true` and
/// emit an `error` event so SSE subscribers and `is_running` never wedge.
struct TurnDoneGuard {
    turn: Arc<Mutex<LiveTurn>>,
    armed: bool,
}

impl TurnDoneGuard {
    fn new(turn: Arc<Mutex<LiveTurn>>) -> Self {
        Self { turn, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TurnDoneGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut g = lock_unpoison(&self.turn);
        if !g.done {
            g.done = true;
            g.file_snapshots.clear();
            g.emit(
                "error",
                json!({
                    "status": "error",
                    "message": "Turn aborted unexpectedly",
                }),
            );
        }
    }
}

impl AgentManager {
    pub fn conv_lock(&self, cid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = lock_unpoison(&self.conv_locks);
        if locks.len() >= MAX_CONV_LOCKS && !locks.contains_key(cid) {
            locks.retain(|_, v| Arc::strong_count(v) > 1 || v.try_lock().is_err());
        }
        locks
            .entry(cid.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn has_queued_prompt(&self, cid: &str) -> bool {
        lock_unpoison(&self.queues)
            .get(cid)
            .map(|q| !q.is_empty())
            .unwrap_or(false)
    }

    pub fn touch_activity(&self) {
        *lock_unpoison(&self.last_activity_ts) = now_ts();
    }

    pub fn last_activity_ts(&self) -> f64 {
        *lock_unpoison(&self.last_activity_ts)
    }

    pub fn active_turns_count(&self) -> usize {
        *lock_unpoison(&self.active_turns)
    }

    pub fn held_subagent_locks_count(&self) -> usize {
        lock_unpoison(&self.held_subagent_locks).len()
    }

    pub fn is_running(&self, cid: &str) -> bool {
        if let Some(t) = lock_unpoison(&self.turns).get(cid).cloned() {
            return !lock_unpoison(&t).done;
        }
        false
    }

    pub fn get_turn_gen(&self, cid: &str) -> u64 {
        lock_unpoison(&self.turn_gens)
            .get(cid)
            .copied()
            .unwrap_or(0)
    }

    pub fn get_live_turn(&self, cid: &str) -> Option<Arc<Mutex<LiveTurn>>> {
        lock_unpoison(&self.turns).get(cid).cloned()
    }

    pub fn live_turn_msg_overlay(&self, cid: &str) -> Option<LiveTurnOverlay> {
        let t = self.get_live_turn(cid)?;
        let g = lock_unpoison(&t);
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
        lock_unpoison(&self.queues)
            .get(cid)
            .map(|q| q.iter().map(|(p, _)| p.clone()).collect())
            .unwrap_or_default()
    }

    pub fn clear_queue(&self, cid: &str) {
        lock_unpoison(&self.queues).remove(cid);
        if let Some(t) = lock_unpoison(&self.turns).get(cid).cloned() {
            let mut g = lock_unpoison(&t);
            if !g.done {
                g.interrupt_for_queue = false;
                g.interrupted_for_queue = false;
                g.emit("queue_update", json!({"queue": []}));
            }
        }
    }

    pub fn list_pending_approvals(&self, cid: &str) -> Vec<Value> {
        lock_unpoison(&self.approvals)
            .values()
            .filter(|a| a.conversation_id == cid)
            .map(|a| a.to_public_json())
            .collect()
    }

    pub fn approval_conversation_id(&self, approval_id: &str) -> Option<String> {
        lock_unpoison(&self.approvals)
            .get(approval_id)
            .map(|a| a.conversation_id.clone())
    }

    pub fn question_conversation_id(&self, question_id: &str) -> Option<String> {
        lock_unpoison(&self.pending_questions)
            .get(question_id)
            .map(|q| q.conversation_id.clone())
    }

    pub fn resolve_approval(&self, approval_id: &str, approved: bool) -> bool {
        let item = lock_unpoison(&self.approvals).remove(approval_id);
        let Some(ap) = item else {
            return false;
        };
        let ok = ap.resolve(approved);
        if let Some(t) = lock_unpoison(&self.turns).get(&ap.conversation_id).cloned() {
            lock_unpoison(&t).emit(
                "approval_resolved",
                json!({"approval_id": approval_id, "approved": approved}),
            );
        }
        ok
    }

    pub fn list_pending_questions(&self, cid: &str) -> Vec<Value> {
        lock_unpoison(&self.pending_questions)
            .values()
            .filter(|q| q.conversation_id == cid)
            .map(|q| q.to_public_json())
            .collect()
    }

    pub fn resolve_question(&self, question_id: &str, answer: Option<Value>) -> bool {
        let item = lock_unpoison(&self.pending_questions).remove(question_id);
        let Some(pq) = item else {
            return false;
        };
        let answered = answer.is_some();
        let ok = pq.resolve(answer);
        if let Some(t) = lock_unpoison(&self.turns).get(&pq.conversation_id).cloned() {
            lock_unpoison(&t).emit(
                "question_resolved",
                json!({
                    "question_id": question_id,
                    "answered": answered,
                    "skipped": !answered,
                }),
            );
        }
        ok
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

        let mut turns_guard = lock_unpoison(&self.turns);
        if let Some(existing) = turns_guard.get(cid).cloned() {
            let mut g = lock_unpoison(&existing);
            if !g.done && !g.cancelled {
                let mut qs = lock_unpoison(&self.queues);
                let q = qs.entry(cid.to_string()).or_default();
                if q.len() < 16 {
                    q.push_back((prompt.clone(), force_compact));
                }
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
            let mut gens = lock_unpoison(&self.turn_gens);
            let next = gens.get(cid).copied().unwrap_or(0) + 1;
            if gens.len() >= MAX_TURN_GENS && !gens.contains_key(cid) {
                gens.retain(|k, _| turns_guard.contains_key(k));
            }
            gens.insert(cid.to_string(), next);
            next
        };

        let turn = Arc::new(Mutex::new(LiveTurn::new(cid, gen, &prompt, force_compact)));
        turns_guard.insert(cid.to_string(), turn.clone());
        // Hold `turns_guard` while consuming any cancel tombstone (lock order:
        // turns -> cancel_tombstones) to eliminate TOCTOU race with cancel_turn.
        {
            let mut tombstones = lock_unpoison(&self.cancel_tombstones);
            if let Some(&ts) = tombstones.get(cid) {
                tombstones.remove(cid);
                if now_ts() - ts <= 3.0 {
                    let mut g = lock_unpoison(&turn);
                    g.cancelled = true;
                    g.cancel_notify.notify_waiters();
                }
            }
        }
        drop(turns_guard);

        let this = self.clone();
        let cid_s = cid.to_string();
        let handle = tokio::spawn(async move {
            this.drive_conversation_turns(cid_s, turn).await;
        });
        (false, Some(handle))
    }

    /// Atomically enqueue `prompt` ONLY if `cid` currently has an active,
    /// non-done, non-cancelled turn. Returns `true` when queued.
    pub fn queue_if_running(&self, cid: &str, raw_prompt: &str) -> bool {
        let force_compact = raw_prompt.starts_with(COMPACT_MARKER);
        let prompt = if force_compact {
            raw_prompt[COMPACT_MARKER.len()..].trim_start().to_string()
        } else {
            raw_prompt.to_string()
        };
        let turns_guard = lock_unpoison(&self.turns);
        let Some(existing) = turns_guard.get(cid).cloned() else {
            return false;
        };
        let mut g = lock_unpoison(&existing);
        if g.done || g.cancelled {
            return false;
        }
        let mut qs = lock_unpoison(&self.queues);
        let q = qs.entry(cid.to_string()).or_default();
        if q.len() < 16 {
            q.push_back((prompt, force_compact));
        }
        let queue_view: Vec<String> = q.iter().map(|(p, _)| p.clone()).collect();
        drop(qs);
        g.interrupt_for_queue = true;
        g.emit("queue_update", json!({"queue": queue_view}));
        if g.running_tools == 0 {
            g.interrupted_for_queue = true;
            g.cancel_notify.notify_waiters();
        }
        true
    }

    pub fn cancel_turn(&self, cid: &str) -> bool {
        self.cancel_turn_inner(cid, true)
    }

    pub(super) fn cancel_turn_inner(&self, cid: &str, record_tombstone: bool) -> bool {
        let mut visited = std::collections::HashSet::new();
        self.cancel_turn_visited(cid, record_tombstone, &mut visited)
    }

    pub(super) fn cancel_turn_visited(
        &self,
        cid: &str,
        record_tombstone: bool,
        visited: &mut std::collections::HashSet<String>,
    ) -> bool {
        if !visited.insert(cid.to_string()) {
            return false;
        }
        lock_unpoison(&self.queues).remove(cid);
        let mut canceled_any = false;
        {
            let turns_guard = lock_unpoison(&self.turns);
            if let Some(t) = turns_guard.get(cid).cloned() {
                let mut g = lock_unpoison(&t);
                if !g.done {
                    let turn_id = g.turn_id.clone();
                    g.cancelled = true;
                    g.cancel_notify.notify_waiters();
                    self.shell_pool.terminate_turn_bg(&turn_id);
                    canceled_any = true;
                }
            }
            if !canceled_any && record_tombstone {
                // Hold `turns_guard` across tombstone insertion (lock order:
                // turns -> cancel_tombstones) so start_or_queue cannot sneak past.
                let mut tombs = lock_unpoison(&self.cancel_tombstones);
                let now = now_ts();
                tombs.retain(|_, ts| now - *ts <= 3.0);
                if tombs.len() >= 512 && !tombs.contains_key(cid) {
                    if let Some(oldest_k) = tombs
                        .iter()
                        .min_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                        .map(|(k, _)| k.clone())
                    {
                        tombs.remove(&oldest_k);
                    }
                }
                tombs.insert(cid.to_string(), now);
            }
        }
        // Cancel any active subagent runs spawned from this conversation immediately.
        // Guarded by `visited` so parent/child cycles can never recurse infinitely.
        for sr in self.db.subagent_runs_list(Some(cid), 64, "") {
            if matches!(sr["status"].as_str(), Some("queued" | "running")) {
                if let Some(rid) = sr["id"].as_str() {
                    self.cancel_subagent_visited(rid, visited);
                }
            }
        }
        let ids: Vec<String> = lock_unpoison(&self.approvals)
            .iter()
            .filter(|(_, a)| a.conversation_id == cid)
            .map(|(k, _)| k.clone())
            .collect();
        for aid in ids {
            self.resolve_approval(&aid, false);
        }
        let qids: Vec<String> = lock_unpoison(&self.pending_questions)
            .iter()
            .filter(|(_, q)| q.conversation_id == cid)
            .map(|(k, _)| k.clone())
            .collect();
        for qid in qids {
            self.resolve_question(&qid, None);
        }
        canceled_any
    }

    pub fn reset_conversation(&self, cid: &str) {
        self.cancel_turn_inner(cid, false);
        lock_unpoison(&self.cancel_tombstones).remove(cid);
        self.invalidate_live_transcript(cid);
        super::kv_diag::clear_conv(cid);
        {
            let mut locks = lock_unpoison(&self.conv_locks);
            if locks
                .get(cid)
                .map(|v| Arc::strong_count(v) == 1)
                .unwrap_or(false)
            {
                locks.remove(cid);
            }
        }
        if let Some(tid) = lock_unpoison(&self.term_lru).remove(cid) {
            self.shell_pool.kill_term(&tid);
        }
    }

    pub fn sweep_finished_turns(&self) {
        const TURN_RETENTION_SECS: f64 = 2.0 * 3600.0;
        let now = now_ts();
        let cids: Vec<String> = lock_unpoison(&self.turns).keys().cloned().collect();
        for cid in cids {
            let is_done = {
                let g = lock_unpoison(&self.turns).get(&cid).cloned();
                match g {
                    None => false,
                    Some(t) => lock_unpoison(&t).done,
                }
            };
            if !is_done {
                lock_unpoison(&self.turn_done_since).remove(&cid);
                continue;
            }
            let first_done = *lock_unpoison(&self.turn_done_since)
                .entry(cid.clone())
                .or_insert(now);
            if now - first_done >= TURN_RETENTION_SECS {
                let mut turns = lock_unpoison(&self.turns);
                let still_done = turns
                    .get(&cid)
                    .map(|t| lock_unpoison(t).done)
                    .unwrap_or(false);
                if still_done {
                    turns.remove(&cid);
                    lock_unpoison(&self.turn_done_since).remove(&cid);
                }
            }
        }
        // Cap total retained finished turns (evict oldest first).
        {
            let mut done_entries: Vec<(String, f64)> = {
                let done_since = lock_unpoison(&self.turn_done_since);
                done_since.iter().map(|(k, v)| (k.clone(), *v)).collect()
            };
            if done_entries.len() > MAX_RETAINED_FINISHED_TURNS {
                done_entries.sort_by(|a, b| a.1.total_cmp(&b.1));
                let to_drop = done_entries.len() - MAX_RETAINED_FINISHED_TURNS;
                let mut turns = lock_unpoison(&self.turns);
                let mut done_since = lock_unpoison(&self.turn_done_since);
                for (cid, _) in done_entries.into_iter().take(to_drop) {
                    let still_done = turns
                        .get(&cid)
                        .map(|t| lock_unpoison(t).done)
                        .unwrap_or(false);
                    if still_done {
                        turns.remove(&cid);
                        done_since.remove(&cid);
                    }
                }
            }
        }
        // Prune expired cancel tombstones (TTL = 10s).
        lock_unpoison(&self.cancel_tombstones).retain(|_, ts| now - *ts <= 10.0);
        {
            let mut lts = lock_unpoison(&self.live_transcripts);
            if lts.len() > MAX_LIVE_TRANSCRIPTS {
                let active: HashSet<String> = lock_unpoison(&self.turns).keys().cloned().collect();
                lts.retain(|k, _| active.contains(k));
                if lts.len() > MAX_LIVE_TRANSCRIPTS {
                    let drop_keys: Vec<String> = lts
                        .keys()
                        .take(lts.len() - MAX_LIVE_TRANSCRIPTS)
                        .cloned()
                        .collect();
                    for k in drop_keys {
                        lts.remove(&k);
                    }
                }
            }
        }
        {
            let active: HashSet<String> = lock_unpoison(&self.turns).keys().cloned().collect();
            let mut locks = lock_unpoison(&self.conv_locks);
            if locks.len() > MAX_CONV_LOCKS {
                locks.retain(|k, v| {
                    active.contains(k) || Arc::strong_count(v) > 1 || v.try_lock().is_err()
                });
            }
            let mut gens = lock_unpoison(&self.turn_gens);
            if gens.len() > MAX_TURN_GENS {
                gens.retain(|k, _| active.contains(k));
            }
            let mut tlru = lock_unpoison(&self.term_lru);
            if tlru.len() > MAX_TERM_LRU {
                tlru.retain(|k, _| active.contains(k));
            }
            let running_wfs = lock_unpoison(&self.workflows_running).clone();
            let mut wf_canc = lock_unpoison(&self.workflows_cancelled);
            if wf_canc.len() > MAX_WF_CANCELLED {
                wf_canc.retain(|k| running_wfs.contains(k));
            }
        }
    }

    pub fn get_internal_proxy_info(&self) -> String {
        get_internal_proxy_base_url()
    }

    async fn drive_conversation_turns(
        self: Arc<Self>,
        cid: String,
        mut current_turn: Arc<Mutex<LiveTurn>>,
    ) {
        loop {
            let (prompt, force_compact, gen) = {
                let g = lock_unpoison(&current_turn);
                (g.prompt.clone(), g.force_compact, g.gen)
            };

            let queued_next = {
                let _active_guard = ActiveTurnGuard(&self.active_turns);
                {
                    let mut cnt = lock_unpoison(&self.active_turns);
                    *cnt += 1;
                }
                self.execute_single_turn(
                    &cid,
                    &current_turn,
                    &prompt,
                    force_compact,
                    None,
                    false,
                    "",
                    "",
                )
                .await
            };
            self.touch_activity();

            if let Some((_next_prompt, _next_compact, next_turn)) = queued_next {
                let _ = gen;
                current_turn = next_turn;
                continue;
            }
            break;
        }
    }

    async fn ensure_engine_model_loaded(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        cfg: &Value,
        upstream: &mut Value,
        selected_model: &str,
        display_model: &str,
    ) {
        let mut waited = 0;
        while self.helper_llm_inflight.load(Ordering::SeqCst) > 0 && waited < 40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            waited += 1;
        }
        if self.helper_llm_inflight.load(Ordering::SeqCst) != 0 {
            tracing::info!("turn start: helper LLM call still in flight; skipping engine load probe to protect KV slot");
            return;
        }
        let up = get_provider_upstream(cfg);
        let ptype = up["type"].as_str().unwrap_or("");
        let provider_label = up["label"].as_str().unwrap_or(ptype);
        let target_opt =
            if !selected_model.is_empty() && !selected_model.eq_ignore_ascii_case("auto") {
                Some(selected_model)
            } else {
                None
            };
        let ro = crate::engines::is_engine_loaded_readonly(&self.http, cfg).await;
        let is_loaded = ro["loaded"].as_bool().unwrap_or(false);
        let is_sleeping = ro["sleeping"].as_bool().unwrap_or(false);
        if is_loaded && !is_sleeping {
            let mode = ro["engine_mode"].as_str().unwrap_or("");
            let needs_specific = matches!(mode, "router" | "v1" | "native") && target_opt.is_some();
            if !needs_specific {
                return;
            }
            if let Some(t) = target_opt {
                let target_clean = clean_model_display_name(t);
                let already = ro["loaded_models"]
                    .as_array()
                    .map(|arr| {
                        arr.iter().any(|x| {
                            x.as_str()
                                .map(|s| {
                                    s.eq_ignore_ascii_case(t)
                                        || clean_model_display_name(s)
                                            .eq_ignore_ascii_case(&target_clean)
                                })
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                if already {
                    return;
                }
            }
        }
        let mut load_cfg = cfg.clone();
        if let Some(m) = target_opt {
            if load_cfg.get("strata").and_then(|v| v.as_object()).is_some() {
                load_cfg["strata"]["model"] = json!(m);
            }
        }
        let detail = if is_sleeping {
            format!("Waking {display_model} on {provider_label}…")
        } else {
            format!("Loading {display_model} on {provider_label}…")
        };
        {
            let mut g = lock_unpoison(turn);
            let phase = json!({"stage": "loading", "detail": detail});
            g.status_phase = Some(phase.clone());
            g.emit("status", phase);
        }
        let idle_mins = self
            .db
            .get_setting("idle_unload_minutes")
            .unwrap_or(json!(30));
        let res = crate::engines::load_engine_model(
            &self.http,
            &load_cfg,
            target_opt,
            &json!({"idle_unload_minutes": idle_mins}),
        )
        .await;
        crate::strata::probe_clear();
        if res["ok"].as_bool() != Some(true) {
            let mut g = lock_unpoison(turn);
            g.emit(
                "status",
                json!({
                    "stage": "warn",
                    "detail": format!(
                        "{provider_label} notice: {}",
                        res["error"].as_str().unwrap_or("engine check failed")
                    )
                }),
            );
        } else {
            *upstream = get_provider_upstream(&load_cfg);
            crate::llama_slots::reset_golden_ready_with_reason(
                "runner::ensure_engine_model_loaded",
            );
        }
    }

    /// Build the request message list for a fresh turn: reuse the warm live
    /// transcript when possible, otherwise assemble a cold start from the DB
    /// history with the pinned root request, resume digest, and plan re-anchor.
    fn build_initial_turn_messages(
        &self,
        ctx: &TurnRunCtx<'_>,
        system_prompt: &str,
        user_msg_id: &str,
        compaction_limit: usize,
    ) -> Vec<Value> {
        let cid = ctx.cid;
        let prompt = ctx.prompt;
        let assistant_msg_id = &ctx.assistant_msg_id;
        let warm_messages = if ctx.subagent_run_id.is_empty() {
            self.load_live_transcript(cid).and_then(|prior| {
                let prior_len = prior.len();
                let prior_sys_sha = prior
                    .first()
                    .and_then(|m| m["content"].as_str())
                    .map(super::kv_diag::short_sha256_str)
                    .unwrap_or_default();
                let cur_sys_sha = super::kv_diag::short_sha256_str(system_prompt);
                let out = prepare_continuation_messages(&prior, system_prompt, prompt);
                tracing::info!(
                    fn_name = "build_initial_turn_messages",
                    cid = %cid,
                    path = if out.is_some() { "warm_continuation" } else { "warm_rejected" },
                    prior_len,
                    out_len = out.as_ref().map(|v| v.len()).unwrap_or(0),
                    sys_drifted = prior_sys_sha != cur_sys_sha,
                    prior_sys_sha = %prior_sys_sha,
                    cur_sys_sha = %cur_sys_sha,
                    "kv_diag: transcript_source"
                );
                out
            })
        } else {
            None
        };
        if let Some(cont) = warm_messages {
            return cont;
        }

        let all_db_msgs = self.db.get_messages(cid);
        tracing::warn!(
            fn_name = "build_initial_turn_messages",
            cid = %cid,
            path = "cold_start",
            db_msg_count = all_db_msgs.len(),
            subagent = !ctx.subagent_run_id.is_empty(),
            sys_sha = %super::kv_diag::short_sha256_str(system_prompt),
            "kv_diag: transcript_source=COLD_START (no reusable live_transcript)"
        );
        let plan = plan_cold_start(
            &all_db_msgs,
            prompt,
            assistant_msg_id,
            user_msg_id,
            system_prompt,
            compaction_limit,
            &self.db.plan_steps_get(cid),
        );
        let (digest, _, _) = super::transcript::build_resume_history_capped(
            &self.db,
            cid,
            &plan.exclude_ids,
            usize::MAX,
            false,
            plan.cold_start_cap,
        );
        if digest.is_empty() {
            return plan.messages;
        }
        super::runner_context::build_cold_start_messages(
            &all_db_msgs,
            prompt,
            assistant_msg_id,
            user_msg_id,
            system_prompt,
            (digest, 0),
            &self.db.plan_steps_get(cid),
        )
    }

    fn finish_turn_cancelled_early(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        assistant_msg_id: &str,
        subagent_run_id: &str,
        done_guard: &mut TurnDoneGuard,
    ) {
        if !assistant_msg_id.is_empty() {
            let _ = self.db.update_message(
                assistant_msg_id,
                None,
                None,
                None,
                None,
                None,
                Some("cancelled"),
            );
        }
        // PREFIX INVARIANT: cancelling before any LLM step started never
        // modified `live_transcript:{cid}`; preserve prior committed turns so
        // the next prompt continues seamlessly instead of cold-starting.
        let _ = (cid, subagent_run_id);
        let mut g = lock_unpoison(turn);
        g.emit(
            "cancelled",
            json!({"status": "cancelled", "assistant_msg_id": assistant_msg_id}),
        );
        g.done = true;
        g.emit("turn_end", json!({"status": "cancelled"}));
        g.file_snapshots.clear();
        g.file_snapshots.shrink_to_fit();
        done_guard.disarm();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_single_turn(
        self: &Arc<Self>,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        prompt: &str,
        force_compact: bool,
        model_override: Option<&str>,
        read_only: bool,
        subagent_role: &str,
        subagent_run_id: &str,
    ) -> Option<(String, bool, Arc<Mutex<LiveTurn>>)> {
        let mut done_guard = TurnDoneGuard::new(turn.clone());
        let _conv_lock = self.conv_lock(cid).lock_owned().await;

        // Audit F1: a Stop that raced turn creation pre-cancels the fresh
        // turn. Short-circuit before any model load / LLM call so the turn
        // settles as cancelled instead of spending tokens on a stopped turn.
        if lock_unpoison(turn).cancelled {
            let mut g = lock_unpoison(turn);
            g.emit("cancelled", json!({"status": "cancelled"}));
            g.done = true;
            g.emit("turn_end", json!({"status": "cancelled"}));
            done_guard.disarm();
            return None;
        }

        let Some(conv) = self.db.get_conversation(cid) else {
            let mut g = lock_unpoison(turn);
            g.emit("error", json!({"message": "Conversation not found"}));
            g.done = true;
            g.emit("turn_end", json!({"status": "error"}));
            done_guard.disarm();
            return None;
        };

        let workspace = conv["workspace"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(get_default_workspace);
        let allow_all = conv["allow_all_tools"].as_bool().unwrap_or(false);
        let review_edits = conv["review_file_edits"].as_bool().unwrap_or(true);
        let approval_mode = if read_only || allow_all {
            "yolo".to_string()
        } else {
            "standard".to_string()
        };
        let review_file_edits = !read_only && review_edits;
        {
            let mut g = lock_unpoison(turn);
            g.emit(
                "approval_mode",
                json!({
                    "mode": approval_mode,
                    "allow_all_tools": allow_all,
                    "review_file_edits": review_edits,
                }),
            );
        }

        let selected_model = model_override
            .filter(|s| !s.is_empty())
            .or_else(|| conv["model"].as_str().filter(|s| !s.is_empty()))
            .unwrap_or("");
        let conv_backend = conv["backend"].as_str().unwrap_or("primary");
        let mut cfg = load_config_cached(&self.db);
        if conv_backend == "gemini" && cfg["provider"]["type"].as_str() != Some("gemini") {
            let gk = super::llm::get_gemini_api_key(&self.db);
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("type".to_string(), json!("gemini"));
                p.insert("api_key".to_string(), json!(gk));
                let gm =
                    if !selected_model.is_empty() && !selected_model.eq_ignore_ascii_case("auto") {
                        selected_model
                    } else {
                        "gemini-2.5-flash"
                    };
                p.insert("model".to_string(), json!(gm));
            }
        } else if !selected_model.is_empty() && !selected_model.eq_ignore_ascii_case("auto") {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("model".to_string(), json!(selected_model));
            }
            if cfg["provider"]["type"].as_str() == Some("strata") {
                if let Some(s) = cfg.get_mut("strata").and_then(|v| v.as_object_mut()) {
                    s.insert("model".to_string(), json!(selected_model));
                }
            }
        }
        let mut upstream = get_provider_upstream(&cfg);

        let conn_type = upstream["type"].as_str().unwrap_or("openai").to_string();
        let active_model = upstream["model"].as_str().unwrap_or("default").to_string();
        let display_model = clean_model_display_name(&active_model);
        let provider_label = upstream["label"].as_str().unwrap_or("Local").to_string();

        let mut user_msg_id = String::new();
        let initial_title = conv["title"].as_str().unwrap_or("").trim().to_string();
        let allow_ai_title = initial_title.is_empty()
            || initial_title == "New Chat"
            || initial_title.starts_with("Chat ");
        // Hoisted so the turn-boundary summary scheduler knows whether THIS turn
        // is the conversation's first user message (first turn must always
        // produce a sidebar summary, even if a stale one exists).
        let mut is_first_user_msg = false;

        if matches!(
            conn_type.as_str(),
            "strata" | "llama_cpp" | "ollama" | "lm_studio" | "vllm"
        ) {
            self.ensure_engine_model_loaded(
                turn,
                &cfg,
                &mut upstream,
                selected_model,
                &display_model,
            )
            .await;
            if lock_unpoison(turn).cancelled {
                self.finish_turn_cancelled_early(cid, turn, "", subagent_run_id, &mut done_guard);
                return None;
            }
        }

        if force_compact {
            lock_unpoison(turn).emit(
                "compaction",
                json!({"active": true, "mode": "manual", "detail": "Compacting conversation state…"}),
            );
            self.perform_compaction(cid, &upstream).await;
            lock_unpoison(turn).emit("compaction", json!({"active": false, "mode": "manual"}));
            if lock_unpoison(turn).cancelled {
                self.finish_turn_cancelled_early(cid, turn, "", subagent_run_id, &mut done_guard);
                return None;
            }
        }

        if !prompt.trim().is_empty() && subagent_run_id.is_empty() {
            let is_first = !self
                .db
                .get_messages(cid)
                .iter()
                .any(|m| m["role"].as_str() == Some("user"));
            is_first_user_msg = is_first;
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
            if allow_ai_title && is_first {
                let first_line = prompt.lines().next().unwrap_or(prompt).trim();
                let auto_title = clean_push_text(first_line, 56);
                if !auto_title.is_empty() {
                    let mut upd = serde_json::Map::new();
                    upd.insert("title".to_string(), json!(auto_title));
                    let _ = self.db.update_conversation_fields(cid, &upd);
                    lock_unpoison(turn).emit("title", json!({"title": auto_title}));
                    // First-message auto title is authoritative: skip the LLM
                    // summary pass (it can't be used here anyway) so no out-of-band
                    // generation pass can race the deterministic title with a stale
                    // LLM title in multi-turn conversations.
                }
            }
            let db = self.db.clone();
            tokio::task::spawn_blocking(move || {
                let removed = backups::sweep_backups(&db);
                if removed > 0 {
                    tracing::info!(removed, "pruned confirmed stale file backup sets");
                }
            });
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

        let persisted = self.db.plan_steps_get(cid);
        {
            let mut g = lock_unpoison(turn);
            if !persisted.is_empty()
                && persisted
                    .iter()
                    .any(|s| !is_complete_step_status(s["status"].as_str().unwrap_or("")))
            {
                g.steps = persisted.clone();
                g.emit("steps", json!({"steps": persisted}));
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

        let compaction_limit = cfg["agent"]["compaction_token_threshold"]
            .as_i64()
            .or_else(|| cfg["provider"]["compaction_token_threshold"].as_i64())
            .filter(|t| *t >= 4_000)
            .unwrap_or(96_000) as usize;

        // v5.9.0: golden-prefill gate — before the first request of a boot,
        // make sure the static system prefix is warm in slot 0 (restore the
        // baked file or bake it on first run) so the very first turn starts
        // with a near-100% prefix cache hit instead of a full prefill.
        //
        // v5.10.0: when `llama_golden_blocking` is ON (default) the gate is
        // BLOCKING: the turn waits for the bake/restore to finish (emitting
        // `golden_prefill` progress events the UI renders as a banner with a
        // progress bar) instead of racing the first request against a cold
        // slot. The UI additionally pre-flights this via
        // /api/llama-slots/ensure before enabling Send, so in practice the
        // bake usually completes before the user's message is even sent; this
        // path is the server-side guarantee (and covers re-bakes after a
        // stale prefix hash, e.g. MCP list or persona changes).
        let reasoning_level = conv["reasoning_level"]
            .as_str()
            .unwrap_or("medium")
            .to_string();
        let has_prior_transcript =
            subagent_run_id.is_empty() && self.load_live_transcript(cid).is_some();
        let last_active_cid_snap = lock_unpoison(&self.last_active_cid).clone();
        let turn_gen_snap = self.get_turn_gen(cid);
        tracing::info!(
            fn_name = "execute_single_turn",
            cid = %cid,
            turn_gen = turn_gen_snap,
            is_first_user_msg,
            has_prior_transcript,
            last_active_cid = %last_active_cid_snap,
            reasoning_level = %reasoning_level,
            conn_type = %conn_type,
            active_slot_conv = ?crate::llama_slots::active_slot_conversation(),
            golden_ready = crate::llama_slots::golden_ready_this_run(),
            compaction_limit,
            "kv_diag: turn_start"
        );
        if upstream["type"].as_str() == Some("llama_cpp") && subagent_run_id.is_empty() {
            // Tier 2 (per-conversation KV cache): restore this chat's saved slot
            // if available (or keep it if already hot in slot 0). Only fall back
            // to Tier 1 golden prefill when no valid conversation snapshot exists
            // AND this is not already the continuing active chat on slot 0.
            let conv_restore = crate::llama_slots::ensure_conversation_slot_restored(
                &self.db,
                &self.http,
                cid,
                &reasoning_level,
            )
            .await;
            let conv_warm = conv_restore["restored"].as_bool().unwrap_or(false);
            let slot_busy = conv_restore["busy"].as_bool().unwrap_or(false);
            let same_continuing_chat =
                has_prior_transcript && last_active_cid_snap == cid && !is_first_user_msg;
            tracing::info!(
                fn_name = "execute_single_turn",
                cid = %cid,
                turn_gen = turn_gen_snap,
                conv_warm,
                slot_busy,
                same_continuing_chat,
                conv_restore = %conv_restore,
                "kv_diag: slot_gate"
            );
            if conv_warm || slot_busy || same_continuing_chat {
                if same_continuing_chat && !conv_warm && !slot_busy {
                    crate::llama_slots::record_slot_event(
                        "runner_slot_gate",
                        format!("skip_golden_for_continuing_chat cid={cid}"),
                    );
                    tracing::info!(
                        cid = %cid,
                        turn_gen = turn_gen_snap,
                        "kv_diag: skipping golden prefill restore to preserve continuing chat's warm slot 0 KV cache"
                    );
                }
                if conv_warm && crate::llama_slots::golden_blocking_enabled(&self.db) {
                    lock_unpoison(turn).emit(
                        "golden_prefill",
                        json!({"done": true, "ok": true, "result": conv_restore}),
                    );
                }
            } else if crate::llama_slots::golden_blocking_enabled(&self.db) {
                loop {
                    if lock_unpoison(turn).cancelled {
                        break;
                    }
                    let mut waited =
                        std::pin::pin!(crate::llama_slots::ensure_golden_prefill_blocking_for(
                            &self.db,
                            &self.http,
                            &reasoning_level,
                        ));
                    let retry_in_flight = loop {
                        tokio::select! {
                            _ = wait_turn_cancel(turn) => {
                                lock_unpoison(turn).emit(
                                    "golden_prefill",
                                    json!({"done": true, "ok": false, "cancelled": true}),
                                );
                                break false;
                            }
                            res = &mut waited => {
                                if res["in_flight"].as_bool().unwrap_or(false) {
                                    break true;
                                }
                                let ok = res["ok"].as_bool().unwrap_or(false);
                                lock_unpoison(turn).emit(
                                    "golden_prefill",
                                    json!({"done": true, "ok": ok, "result": res}),
                                );
                                break false;
                            }
                            _ = tokio::time::sleep(Duration::from_millis(400)) => {
                                let prog = crate::llama_slots::golden_progress(&self.db);
                                lock_unpoison(turn).emit(
                                    "golden_prefill",
                                    json!({"done": false, "progress": prog}),
                                );
                            }
                        }
                    };
                    if !retry_in_flight {
                        break;
                    }
                    tokio::select! {
                        _ = wait_turn_cancel(turn) => break,
                        _ = tokio::time::sleep(Duration::from_millis(400)) => {}
                    }
                }
            } else {
                crate::llama_slots::ensure_golden_prefill_for(
                    &self.db,
                    &self.http,
                    &reasoning_level,
                )
                .await;
            }
            if lock_unpoison(turn).cancelled {
                self.finish_turn_cancelled_early(
                    cid,
                    turn,
                    &assistant_msg_id,
                    subagent_run_id,
                    &mut done_guard,
                );
                return None;
            }
        }

        let mut system_prompt =
            self.build_system_prompt(cid, &conv, &workspace, read_only, subagent_role);
        system_prompt.push_str("\n\n");
        system_prompt.push_str(COMPACTION_PROTOCOL);

        let selected_mcp_ids: Vec<String> = conv["mcp_servers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mcp_tools = if read_only {
            Vec::new()
        } else {
            crate::mcp::discover_enabled_mcp_tools(&self.http, &self.db, &selected_mcp_ids).await
        };
        if lock_unpoison(turn).cancelled {
            self.finish_turn_cancelled_early(
                cid,
                turn,
                &assistant_msg_id,
                subagent_run_id,
                &mut done_guard,
            );
            return None;
        }
        let mcp_map: HashMap<String, crate::mcp::McpToolSpec> = mcp_tools
            .iter()
            .map(|t| (t.exposed_name.clone(), t.clone()))
            .collect();

        let allow_subagents = subagent_run_id.is_empty() && self.native_subagents_enabled();
        let orchestrator_only = allow_subagents && self.orchestrator_only_enabled();

        // v5.8.0: every enabled MCP tool's FULL schema is advertised on every
        // request — the lazy/deferred loading (v5.5.8..v5.7.1) is removed.
        // Rationale: the engine matches the KV cache on the rendered prompt
        // prefix, and the tools array renders AHEAD of all messages, so any
        // mid- or cross-turn change to the advertised tools SET forces a full
        // re-prefill (0 KV tokens reused). Deferral churned that set every time
        // a schema was activated on demand; with a small MCP tool inventory the
        // token cost of advertising everything is far cheaper than the
        // re-prefill it caused. See /home/matt/prefill_probe/FINDINGS_R2.md.
        let tool_schemas = builtin_tool_schemas(
            read_only,
            allow_subagents,
            subagent_run_id.is_empty(),
            orchestrator_only,
            &mcp_tools,
        );

        let run_ctx = TurnRunCtx {
            cid,
            turn,
            workspace,
            approval_mode,
            review_file_edits,
            allow_outside_reads: conv["allow_outside_reads"].as_bool().unwrap_or(false),
            read_only,
            allow_subagents,
            orchestrator_only,
            mcp_map,
            prompt,
            assistant_msg_id: assistant_msg_id.clone(),
            subagent_run_id,
        };

        // v5.8.1: steer-after-stop prefill fix. When a queued prompt is promoted
        // into a new LiveTurn, the previous (steered) turn has already persisted a
        // canonical transcript that ends with that queued user prompt. Reusing the
        // warm transcript preserves the KV prefix; appending the prompt again would
        // create a duplicate user message and invalidate the prefix.
        let queued_prompt_is_trailing_user = self
            .load_live_transcript(cid)
            .map(|prior| {
                let sanitized = sanitize_live_transcript(&prior);
                sanitized
                    .last()
                    .map(|m| {
                        m["role"].as_str() == Some("user")
                            && m["content"].as_str().unwrap_or("").trim() == prompt.trim()
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let mut messages = if queued_prompt_is_trailing_user {
            self.load_live_transcript(cid)
                .and_then(|prior| prepare_continuation_messages(&prior, &system_prompt, ""))
                .unwrap_or_else(|| {
                    self.build_initial_turn_messages(
                        &run_ctx,
                        &system_prompt,
                        &user_msg_id,
                        compaction_limit,
                    )
                })
        } else {
            self.build_initial_turn_messages(
                &run_ctx,
                &system_prompt,
                &user_msg_id,
                compaction_limit,
            )
        };
        if is_first_user_msg && allow_ai_title && subagent_run_id.is_empty() {
            if let Some(last) = messages.last_mut() {
                if last["role"].as_str() == Some("user") {
                    if let Some(text) = last["content"].as_str() {
                        if !text.contains("<chat_meta_instruction>") {
                            last["content"] = json!(format!(
                                "{text}\n\n<chat_meta_instruction>Start your very first visible output (outside <think>, before any prose or tool call) with this single metadata line — the app strips it immediately before display, so it is not preamble: [[CHAT_META: title=\"<3-5 word Title-Case title>\" | summary=\"<short 6-14 word summary>\"]]</chat_meta_instruction>"
                            ));
                        }
                    }
                }
            }
        }
        let is_gemini = upstream["type"].as_str() == Some("gemini");
        let base_url = upstream["base_url"]
            .as_str()
            .unwrap_or("http://127.0.0.1:8080/v1")
            .trim_end_matches('/')
            .to_string();
        let mut api_key = upstream["api_key"].as_str().unwrap_or("").to_string();
        if is_gemini && (api_key.trim().is_empty() || api_key == "none") {
            let gk = super::llm::get_gemini_api_key(&self.db);
            if !gk.is_empty() {
                api_key = gk;
            }
        }
        if api_key.trim().is_empty() {
            api_key = "none".to_string();
        }
        let extra_headers = upstream["extra_headers"].clone();
        let mut model_id = upstream["model"].as_str().unwrap_or("default").to_string();
        let gkey_for_status = super::llm::get_gemini_api_key(&self.db);
        let turn_status =
            crate::providers::get_unified_status(&self.http, &cfg, &gkey_for_status).await;
        if lock_unpoison(turn).cancelled {
            self.finish_turn_cancelled_early(
                cid,
                turn,
                &assistant_msg_id,
                subagent_run_id,
                &mut done_guard,
            );
            return None;
        }
        // Resolve "auto"/"default" and map display names to exact wire raw_id from models_detail.
        let details = turn_status["models_detail"].as_array();
        let is_chat_detail = |d: &Value| {
            let t = d["type"].as_str().unwrap_or("llm").to_ascii_lowercase();
            t != "embedding" && t != "embeddings"
        };
        if model_id.is_empty()
            || model_id.eq_ignore_ascii_case("auto")
            || model_id.eq_ignore_ascii_case("default")
        {
            let loaded_set: Vec<String> = turn_status["loaded_models"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let resolved = details
                .and_then(|arr| {
                    arr.iter()
                        .filter(|d| is_chat_detail(d))
                        .find(|d| {
                            let id = d["id"].as_str().unwrap_or("");
                            let raw = d["raw_id"].as_str().unwrap_or("");
                            loaded_set.iter().any(|lm| {
                                lm.eq_ignore_ascii_case(id) || lm.eq_ignore_ascii_case(raw)
                            })
                        })
                        .and_then(|d| {
                            d["raw_id"]
                                .as_str()
                                .or_else(|| d["id"].as_str())
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                        })
                })
                .or_else(|| {
                    turn_status["model"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto"))
                        .map(|s| {
                            details
                                .and_then(|arr| {
                                    arr.iter().find(|d| {
                                        d["id"]
                                            .as_str()
                                            .map(|x| x.eq_ignore_ascii_case(s))
                                            .unwrap_or(false)
                                            || d["raw_id"]
                                                .as_str()
                                                .map(|x| x.eq_ignore_ascii_case(s))
                                                .unwrap_or(false)
                                    })
                                })
                                .and_then(|d| d["raw_id"].as_str())
                                .unwrap_or(s)
                                .to_string()
                        })
                })
                .or_else(|| {
                    details.and_then(|arr| {
                        arr.iter().filter(|d| is_chat_detail(d)).find_map(|d| {
                            d["raw_id"]
                                .as_str()
                                .or_else(|| d["id"].as_str())
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                        })
                    })
                });
            model_id = resolved.unwrap_or_else(|| {
                if is_gemini {
                    "gemini-2.5-flash".to_string()
                } else {
                    "default".to_string()
                }
            });
        } else if let Some(raw_match) = details.and_then(|arr| {
            arr.iter().find_map(|d| {
                let id = d["id"].as_str().unwrap_or("");
                let raw = d["raw_id"].as_str().unwrap_or("");
                if (raw.eq_ignore_ascii_case(&model_id) || id.eq_ignore_ascii_case(&model_id))
                    && !raw.is_empty()
                {
                    Some(raw.to_string())
                } else {
                    None
                }
            })
        }) {
            model_id = raw_match;
        }
        upstream["model"] = json!(model_id);
        let turn_context_native = turn_status["context_native"].as_i64().unwrap_or(0);
        let turn_reasoning_opts =
            super::llm::resolve_reasoning_opts(&reasoning_level, &turn_status);
        // Cache resolved caps under the key `one_shot_completion` checks so
        // compaction matches stream_openai_step's reasoning configuration.
        if !is_gemini {
            let root = crate::engines::root_url_from_base(&base_url);
            let ckey = crate::strata::reasoning_caps_cache_key(
                &root,
                crate::strata::effective_api_key(&api_key),
            );
            crate::cache::cache_set(
                &ckey,
                json!({
                    "reasoning_levels": turn_status["reasoning_levels"],
                    "default_reasoning_level": turn_status["default_reasoning_level"],
                    "native_reasoning_effort": turn_status["native_reasoning_effort"],
                    "reasoning_effort_rejected": turn_status["reasoning_effort_rejected"],
                    "supports_thinking_toggle": turn_status["supports_thinking_toggle"],
                }),
                60.0,
            );
        }

        let mut total_prompt_tokens = 0i64;
        let mut total_completion_tokens = 0i64;
        let mut last_prompt_tokens = 0i64;
        let mut last_completion_tokens = 0i64;
        let mut last_cache_n = 0i64;
        let mut last_pps: Option<f64> = None;
        let mut final_status = "done".to_string();
        let mut loop_error = String::new();
        let mut recovery = TurnLoopState::new();
        let completed_naturally;
        let mut last_step_text = String::new();
        let mut steps_since_plan_update = 0u32;
        let mut active_bg_cmds: HashMap<String, String> = HashMap::new();
        let mut bg_shell_states: HashMap<String, PreShellFileState> = HashMap::new();
        let mut meta_ctx = StreamStepMetaCtx {
            enabled: subagent_run_id.is_empty(),
            allow_ai_title,
            meta_from_llm: false,
            meta_summary: String::new(),
            thought_meta_buf: String::new(),
            content_loop_reported: false,
        };

        // v5.11.0: no step limit by default — turns run until the model
        // finishes (or the user cancels). Set AGY_MAX_TURN_STEPS to a
        // positive integer only to re-impose an explicit cap.
        let max_turn_steps: Option<u32> = std::env::var("AGY_MAX_TURN_STEPS")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&n| n > 0)
            .or(MAX_TURN_STEPS);
        let mut step_iter: u32 = 0;
        loop {
            step_iter += 1;
            if let Some(limit) = max_turn_steps {
                if step_iter > limit {
                    final_status = "error".to_string();
                    loop_error = format!("Turn exceeded maximum step limit ({limit}).");
                    completed_naturally = true;
                    break;
                }
            }
            {
                let g = lock_unpoison(turn);
                if g.cancelled {
                    final_status = "cancelled".to_string();
                    completed_naturally = true;
                    break;
                }
                if g.interrupted_for_queue {
                    final_status = "done".to_string();
                    completed_naturally = true;
                    break;
                }
            }

            if (last_prompt_tokens.max(0) as usize >= compaction_limit
                || estimate_messages_tokens(&messages) >= compaction_limit)
                && recovery.try_auto_compaction()
            {
                self.compact_turn_messages(cid, turn, &upstream, &mut messages)
                    .await;
                last_prompt_tokens = 0;
                // v5.5.2: plan-recall backstop — keep the authoritative card pinned
                // in the compacted transcript so the model stays on the active step.
                let plan_steps = self.db.plan_steps_get(cid);
                if !plan_steps.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": format!(
                            "[PLAN RE-ANCHOR] Context was compacted. This is the authoritative persisted plan — work strictly in this row order and call `get_steps` if you need to confirm state:\n{}",
                            format_plan_status(&plan_steps)
                        ),
                    }));
                }
            }

            let notice_pending = if super::loop_detector::loop_detection_enabled() {
                lock_unpoison(turn).loop_notice_pending
            } else {
                false
            };
            if notice_pending {
                {
                    let mut g = lock_unpoison(turn);
                    g.loop_notice_pending = false;
                    g.loop_detector.reset();
                    g.content_loop_detector.reset();
                }
                if !is_gemini {
                    tracing::info!(
                        cid = cid,
                        step = step_iter,
                        "injecting LOOP-RECOVERY notice after detected thinking loop"
                    );
                    messages.push(json!({"role": "user", "content": super::LOOP_RESTART_NOTICE}));
                }
            }

            // The advertised tool set is FIXED for the whole turn (all enabled
            // MCP schemas up front), so every step sends byte-identical tools —
            // the KV cache prefix stays valid across steps and turns.
            *lock_unpoison(&self.last_active_cid) = cid.to_string();
            // v5.17.3 sticky: arm the per-step burst reset so the first
            // visible chunk of this step replaces the previous burst in
            // LiveTurn::content (see apply_stream_text_chunk). A step that
            // emits no text leaves the flag unset and the previous burst
            // intact.
            lock_unpoison(turn).step_text_started = false;
            // Pin llama.cpp turns to slot 0 (the golden-prefill slot)
            // and ask for prefix reuse. Subagent runs share the same
            // single-slot server, so pinning them would evict the parent
            // conversation's warm prefix; leave them unpinned.
            let pin_slot_zero = !is_gemini
                && upstream["type"].as_str() == Some("llama_cpp")
                && subagent_run_id.is_empty();
            let reasoning_desc = match turn_reasoning_opts.as_ref() {
                Some(o) => format!(
                    "effort={:?},thinking={:?}",
                    o.reasoning_effort, o.enable_thinking
                ),
                None => "none".to_string(),
            };
            let req_fp = super::kv_diag::build_fingerprint(
                cid,
                turn_gen_snap,
                step_iter,
                &model_id,
                pin_slot_zero,
                &messages,
                &tool_schemas,
                &reasoning_desc,
            );
            let req_sys_sha = req_fp.sys_sha.clone();
            let req_tools_sha = req_fp.tools_sha.clone();
            let req_tools_count = req_fp.tools_count;
            let req_msg_count = req_fp.msg_count;
            let req_msg_bytes = req_fp.total_msg_bytes;
            let prefix_diff = if subagent_run_id.is_empty() {
                super::kv_diag::record_and_diff_request(req_fp)
            } else {
                super::kv_diag::PrefixDiff::default()
            };
            if prefix_diff.is_mutated() {
                tracing::error!(
                    fn_name = "execute_single_turn",
                    cid = %cid,
                    turn_gen = turn_gen_snap,
                    step = step_iter,
                    prev_turn_gen = prefix_diff.prev_turn_gen,
                    prev_step = prefix_diff.prev_step_iter,
                    prev_msg_count = prefix_diff.prev_msg_count,
                    cur_msg_count = req_msg_count,
                    mutated_fields = ?prefix_diff.mutated_fields,
                    first_diff_msg_idx = ?prefix_diff.first_diff_msg_idx,
                    diff_detail = %prefix_diff.diff_detail,
                    recent_slot_events = ?crate::llama_slots::recent_slot_events(16),
                    "kv_diag: PREFIX_MUTATED before sending LLM request"
                );
            } else if step_iter == 1 {
                tracing::info!(
                    fn_name = "execute_single_turn",
                    cid = %cid,
                    turn_gen = turn_gen_snap,
                    step = step_iter,
                    model_id = %model_id,
                    pin_slot_zero,
                    reasoning = %reasoning_desc,
                    sys_sha = %req_sys_sha,
                    tools_sha = %req_tools_sha,
                    tools_count = req_tools_count,
                    msg_count = req_msg_count,
                    msg_bytes = req_msg_bytes,
                    same_cid_as_prev_slot_req = prefix_diff.same_cid_as_prev_slot_req,
                    prev_slot_cid = %prefix_diff.prev_slot_cid,
                    prev_prompt_tokens = prefix_diff.prev_prompt_tokens,
                    "kv_diag: step1_request_prefix"
                );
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
                    &reasoning_level,
                )
                .await
            } else {
                self.stream_openai_step(
                    cid,
                    &base_url,
                    &api_key,
                    &extra_headers,
                    &model_id,
                    &messages,
                    &tool_schemas,
                    turn,
                    &mut meta_ctx,
                    turn_reasoning_opts.as_ref(),
                    pin_slot_zero,
                )
                .await
            };

            let mut step = match step_out {
                Ok(s) => s,
                Err(e) => {
                    if is_context_overflow_error(&e) && recovery.try_ctx_recovery() {
                        self.compact_turn_messages(cid, turn, &upstream, &mut messages)
                            .await;
                        last_prompt_tokens = 0;
                        continue;
                    }
                    final_status = "error".to_string();
                    loop_error = e;
                    completed_naturally = true;
                    break;
                }
            };

            {
                let g = lock_unpoison(turn);
                if g.cancelled {
                    final_status = "cancelled".to_string();
                    completed_naturally = true;
                    break;
                }
                if g.interrupted_for_queue || step.finish_reason == "cancelled" {
                    final_status = if g.cancelled {
                        "cancelled".to_string()
                    } else {
                        "done".to_string()
                    };
                    completed_naturally = true;
                    last_step_text = step.text.clone();
                    break;
                }
            }

            if step_iter == 1
                && is_first_user_msg
                && !has_prior_transcript
                && upstream["type"].as_str() == Some("llama_cpp")
                && subagent_run_id.is_empty()
                && !read_only
                && selected_mcp_ids.is_empty()
                && step.prompt_tokens >= 1024
                && system_prompt
                    == crate::agent::build_golden_system_prompt_for(&self.db, &reasoning_level)
            {
                crate::llama_slots::record_golden_turn_cache_result(
                    step.prompt_tokens,
                    step.cache_n,
                );
            }
            if subagent_run_id.is_empty() {
                super::kv_diag::record_step_usage(cid, step.prompt_tokens, step.cache_n);
                let prev_pt = if step_iter > 1 {
                    last_prompt_tokens
                } else {
                    prefix_diff.prev_prompt_tokens
                };
                let re_prefilled = (step.prompt_tokens - step.cache_n).max(0);
                let hit_pct = if step.prompt_tokens > 0 {
                    (step.cache_n as f64 / step.prompt_tokens as f64) * 100.0
                } else {
                    0.0
                };
                let unexpected_miss = upstream["type"].as_str() == Some("llama_cpp")
                    && step.prompt_tokens >= 1024
                    && (step.cache_n == 0 || (prev_pt > 0 && step.cache_n + 256 < prev_pt));
                if unexpected_miss {
                    let live_slot_after = crate::llama_slots::snapshot_slot_0_diag(&self.db).await;
                    crate::llama_slots::record_slot_event(
                        "kv_cache_miss",
                        format!(
                            "cid={cid} gen={turn_gen_snap} step={step_iter} pt={} cache_n={} prev_pt={prev_pt} mutated={}",
                            step.prompt_tokens,
                            step.cache_n,
                            prefix_diff.is_mutated()
                        ),
                    );
                    tracing::warn!(
                        fn_name = "execute_single_turn",
                        cid = %cid,
                        turn_gen = turn_gen_snap,
                        step = step_iter,
                        prompt_tokens = step.prompt_tokens,
                        cache_n = step.cache_n,
                        prev_prompt_tokens = prev_pt,
                        re_prefilled_tokens = re_prefilled,
                        hit_pct = format!("{hit_pct:.1}%"),
                        same_cid_as_prev_slot_req = prefix_diff.same_cid_as_prev_slot_req,
                        prev_slot_cid = %prefix_diff.prev_slot_cid,
                        prefix_mutated = prefix_diff.is_mutated(),
                        mutated_fields = ?prefix_diff.mutated_fields,
                        first_diff_msg_idx = ?prefix_diff.first_diff_msg_idx,
                        diff_detail = %prefix_diff.diff_detail,
                        sys_sha = %req_sys_sha,
                        tools_sha = %req_tools_sha,
                        reasoning = %reasoning_desc,
                        live_slot_after = %live_slot_after,
                        recent_slot_events = ?crate::llama_slots::recent_slot_events(24),
                        "kv_diag: KV_CACHE_MISS detected"
                    );
                } else if step_iter == 1 || re_prefilled >= 2048 {
                    tracing::info!(
                        fn_name = "execute_single_turn",
                        cid = %cid,
                        turn_gen = turn_gen_snap,
                        step = step_iter,
                        prompt_tokens = step.prompt_tokens,
                        cache_n = step.cache_n,
                        prev_prompt_tokens = prev_pt,
                        re_prefilled_tokens = re_prefilled,
                        hit_pct = format!("{hit_pct:.1}%"),
                        "kv_diag: step_usage"
                    );
                }
                if prev_pt > 0 && step.prompt_tokens > 0 && step.prompt_tokens + 256 < prev_pt {
                    tracing::error!(
                        fn_name = "execute_single_turn",
                        cid = %cid,
                        turn_gen = turn_gen_snap,
                        step = step_iter,
                        prev_prompt_tokens = prev_pt,
                        cur_prompt_tokens = step.prompt_tokens,
                        msg_count = req_msg_count,
                        prefix_mutated = prefix_diff.is_mutated(),
                        mutated_fields = ?prefix_diff.mutated_fields,
                        first_diff_msg_idx = ?prefix_diff.first_diff_msg_idx,
                        diff_detail = %prefix_diff.diff_detail,
                        "kv_diag: PROMPT_TOKENS_DROPPED"
                    );
                }
            }
            total_prompt_tokens += step.prompt_tokens;
            total_completion_tokens += step.completion_tokens;
            if step.prompt_tokens > 0 {
                last_prompt_tokens = step.prompt_tokens;
                last_completion_tokens = step.completion_tokens;
            }
            if step.cache_n > 0 {
                last_cache_n = step.cache_n;
            }
            if step.predicted_per_second.is_some() {
                last_pps = step.predicted_per_second;
            }
            if step.prompt_tokens > 0 || step.completion_tokens > 0 {
                let mut cu = serde_json::Map::new();
                cu.insert(
                    "context_used".to_string(),
                    json!(step.prompt_tokens + step.completion_tokens),
                );
                let _ = self.db.update_conversation_fields(cid, &cu);
                let mut g = lock_unpoison(turn);
                g.total_tokens = (total_prompt_tokens + total_completion_tokens).max(0) as u64;
                let mut usage_ev = json!({
                    "prompt_tokens": step.prompt_tokens,
                    "completion_tokens": step.completion_tokens,
                    "total_tokens": step.prompt_tokens + step.completion_tokens,
                    "cache_n": step.cache_n,
                    "source": "usage_log",
                });
                if turn_context_native > 0 {
                    usage_ev["context_native"] = json!(turn_context_native);
                }
                if let Some(pps) = step.predicted_per_second {
                    usage_ev["predicted_per_second"] = json!(pps);
                }
                g.emit("usage", usage_ev);
            } else {
                let est_prompt = estimate_messages_tokens(&messages) as i64;
                let est_comp = step.text.len().div_ceil(4) as i64;
                if est_prompt > 0 {
                    let mut cu = serde_json::Map::new();
                    cu.insert("context_used".to_string(), json!(est_prompt + est_comp));
                    let _ = self.db.update_conversation_fields(cid, &cu);
                    let mut g = lock_unpoison(turn);
                    let mut usage_ev = json!({
                        "prompt_tokens": est_prompt,
                        "completion_tokens": est_comp,
                        "total_tokens": est_prompt + est_comp,
                        "cache_n": step.cache_n,
                        "estimated": true,
                        "source": "estimate",
                    });
                    if turn_context_native > 0 {
                        usage_ev["context_native"] = json!(turn_context_native);
                    }
                    g.emit("usage", usage_ev);
                }
            }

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
                    let mut g = lock_unpoison(turn);
                    strip_leaked_tool_call_from_turn(&mut g);
                    let synced = g.content.clone();
                    g.emit("content_sync", json!({"content": synced}));
                }
            } else if !step.text.is_empty() {
                let low = step.text.to_ascii_lowercase();
                if (low.contains("<tool_call>") && low.contains("</tool_call>"))
                    || low.contains("atem:")
                    || low.contains("<|eot|>")
                {
                    let mut g = lock_unpoison(turn);
                    strip_complete_leaked_calls_from_turn(&mut g);
                    let synced = g.content.clone();
                    step.text = synced.clone();
                    g.emit("content_sync", json!({"content": synced}));
                }
            }

            if step.tool_calls.is_empty() {
                if let Some(leaked) = detect_leaked_tool_call(&step.text) {
                    if recovery.try_leaked_retry() {
                        {
                            let mut g = lock_unpoison(turn);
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
                if matches!(step.finish_reason.as_str(), "length" | "truncated")
                    && recovery.try_length_retry()
                {
                    messages.push(json!({"role": "assistant", "content": step.text}));
                    messages.push(json!({
                        "role": "user",
                        "content": "System notice: Your previous generation was cut short mid-response (`finish_reason=length`/stream truncation). Continue directly from where you stopped and finish any pending edits cleanly without repeating earlier text."
                    }));
                    continue;
                }

                active_bg_cmds.retain(|id, _| {
                    !self
                        .shell_pool
                        .bg_status_snapshot(id)
                        .map(|(done, _, _)| done)
                        .unwrap_or(true)
                });
                let done_bg_ids: Vec<String> = bg_shell_states
                    .keys()
                    .filter(|id| {
                        self.shell_pool
                            .bg_status_snapshot(id)
                            .map(|(done, _, _)| done)
                            .unwrap_or(true)
                    })
                    .cloned()
                    .collect();
                if !done_bg_ids.is_empty() {
                    self.reconcile_bg_shell_ids(
                        turn,
                        &run_ctx.workspace,
                        &mut bg_shell_states,
                        done_bg_ids,
                    )
                    .await;
                }
                if !active_bg_cmds.is_empty() && recovery.try_bg_wait() {
                    match self
                        .wait_active_bg_commands(turn, &mut active_bg_cmds)
                        .await
                    {
                        None => {
                            final_status = "cancelled".to_string();
                            completed_naturally = true;
                            break;
                        }
                        Some(msg) if !msg.is_empty() => {
                            let finished_bg: Vec<String> = bg_shell_states
                                .keys()
                                .filter(|id| !active_bg_cmds.contains_key(*id))
                                .cloned()
                                .collect();
                            if !finished_bg.is_empty() {
                                self.reconcile_bg_shell_ids(
                                    turn,
                                    &run_ctx.workspace,
                                    &mut bg_shell_states,
                                    finished_bg,
                                )
                                .await;
                            }
                            messages.push(json!({"role": "assistant", "content": step.text}));
                            messages.push(json!({"role": "user", "content": msg}));
                            continue;
                        }
                        Some(_) => {}
                    }
                }

                if recovery.try_holistic_retry() {
                    let incomplete_titles: Vec<String> = lock_unpoison(turn)
                        .steps
                        .iter()
                        .filter(|s| matches!(s["status"].as_str(), Some("in_progress" | "pending")))
                        .filter_map(|s| s["title"].as_str().map(str::to_string))
                        .collect();
                    if !incomplete_titles.is_empty() {
                        messages.push(json!({"role": "assistant", "content": step.text}));
                        messages.push(json!({
                            "role": "user",
                            "content": format!(
                                "System notice: You attempted to conclude while plan steps remain incomplete ({}). Stay silent in chat, invoke the next tool calls directly to complete and verify every remaining step, and mark steps `done` via `update_steps` before giving your final response.",
                                incomplete_titles.join(", ")
                            )
                        }));
                        continue;
                    }
                }
                if step_iter > 1
                    && is_dangling_colon_text(&step.text)
                    && recovery.try_dangling_retry()
                {
                    messages.push(json!({"role": "assistant", "content": step.text}));
                    messages.push(json!({
                        "role": "user",
                        "content": "System notice: Your message stopped after introducing a next step (`...:` ) without invoking a tool call. Do not narrate in chat — invoke the next tool call silently now and save your chat reply for the final turn after all work is completed."
                    }));
                    continue;
                }
                completed_naturally = true;
                last_step_text = step.text.clone();
                break;
            }

            self.process_step_tool_calls(
                &run_ctx,
                &step,
                &mut messages,
                &mut active_bg_cmds,
                &mut bg_shell_states,
                &mut steps_since_plan_update,
            )
            .await;
        }

        if !completed_naturally && final_status == "done" {
            final_status = "error".to_string();
            loop_error = "Agent loop ended unexpectedly without completing the task.".to_string();
        }

        if !bg_shell_states.is_empty() {
            let remaining_done: Vec<String> = bg_shell_states
                .keys()
                .filter(|id| {
                    self.shell_pool
                        .bg_status_snapshot(id)
                        .map(|(done, _, _)| done)
                        .unwrap_or(true)
                })
                .cloned()
                .collect();
            self.reconcile_bg_shell_ids(
                turn,
                &run_ctx.workspace,
                &mut bg_shell_states,
                remaining_done,
            )
            .await;
        }
        self.refresh_turn_file_changes(turn, &run_ctx.workspace)
            .await;

        let (final_content, final_thinking, final_tools, final_steps, fin_steps_to_persist) = {
            let mut g = lock_unpoison(turn);
            let fin_steps = finalize_steps(&g.steps, &final_status);
            let fin_steps_to_persist = if !fin_steps.is_empty() {
                g.steps = fin_steps.clone();
                g.emit("steps", json!({"steps": fin_steps}));
                Some(fin_steps)
            } else {
                None
            };
            if !loop_error.is_empty() && g.content.is_empty() {
                g.content = format!("Error: {loop_error}");
            }
            // v5.17.0: the persisted reply is the final text burst, not the
            // concatenation of every step's narration. Prefer the last
            // step's text; fall back to the live overlay only when no final
            // step produced text.
            let mut final_content = if !last_step_text.trim().is_empty() {
                last_step_text.clone()
            } else {
                g.content.clone()
            };
            if !final_content.is_empty()
                && (contains_leaked_meta_tag(&final_content)
                    || crate::agent::contains_leaked_tool_markup(&final_content))
            {
                let mut cleaned = if contains_leaked_meta_tag(&final_content) {
                    strip_chat_meta_tags(&final_content)
                } else {
                    final_content.clone()
                };
                if crate::agent::contains_leaked_tool_markup(&cleaned) {
                    cleaned = crate::agent::strip_leaked_atem_outside_fences(&cleaned);
                }
                if cleaned != final_content {
                    tracing::info!(
                        "stripped leaked CHAT_TITLE/CHAT_META/PLAN or atem tool markup from final content"
                    );
                    final_content = cleaned;
                    g.content = final_content.clone();
                    let synced = g.content.clone();
                    g.emit("content_sync", json!({"content": synced}));
                }
            }
            let segments = g.build_live_segments();
            (
                final_content,
                g.thinking.clone(),
                g.tools.clone(),
                segments,
                fin_steps_to_persist,
            )
        };
        if let Some(fin_steps) = fin_steps_to_persist {
            let _ = self.db.plan_steps_set(cid, &fin_steps);
        }

        let final_prompt_occ = if last_prompt_tokens > 0 {
            last_prompt_tokens
        } else {
            estimate_messages_tokens(&messages) as i64
        };
        let final_comp_occ = if last_completion_tokens > 0 {
            last_completion_tokens
        } else {
            total_completion_tokens
        };
        let mut persisted_usage = json!({
            "prompt_tokens": final_prompt_occ,
            "completion_tokens": final_comp_occ,
            "cumulative_prompt_tokens": total_prompt_tokens,
            "cumulative_completion_tokens": total_completion_tokens,
            "total_tokens": total_prompt_tokens + total_completion_tokens,
            "cache_n": last_cache_n,
            "source": if last_prompt_tokens > 0 { "message" } else { "estimate" },
        });
        if last_prompt_tokens == 0 && final_prompt_occ > 0 {
            persisted_usage["estimated"] = json!(true);
        }
        if turn_context_native > 0 {
            persisted_usage["context_native"] = json!(turn_context_native);
        }
        if let Some(pps) = last_pps {
            persisted_usage["predicted_per_second"] = json!(pps);
        }
        let _ = self.db.update_message(
            &run_ctx.assistant_msg_id,
            Some(&final_content),
            Some(&final_thinking),
            Some(&json!(final_tools)),
            Some(&persisted_usage),
            Some(&json!(final_steps)),
            Some(&final_status),
        );

        let interrupted_for_queue = lock_unpoison(turn).interrupted_for_queue;
        // Persist the canonical transcript once at the turn boundary.
        // Tool-result clearing is opt-in (OFF by default) to preserve the
        // historical KV prefix verbatim. `save_live_transcript` also sanitizes
        // trailing dangling tool_calls; doing both in one write avoids races.
        let final_transcript_saved =
            subagent_run_id.is_empty() && final_status == "done" && !interrupted_for_queue;
        if final_transcript_saved {
            let reply_for_transcript = {
                let raw = if !last_step_text.trim().is_empty() {
                    last_step_text.as_str()
                } else {
                    final_content.as_str()
                };
                if contains_leaked_meta_tag(raw) {
                    strip_chat_meta_tags(raw)
                } else {
                    raw.to_string()
                }
            };
            let trimmed_reply = reply_for_transcript.trim();
            if !trimmed_reply.is_empty() {
                let last_is_same = messages
                    .last()
                    .filter(|m| {
                        m["role"].as_str() == Some("assistant") && m.get("tool_calls").is_none()
                    })
                    .and_then(|m| m["content"].as_str())
                    .map(|c| c.trim() == trimmed_reply)
                    .unwrap_or(false);
                if !last_is_same {
                    messages.push(json!({"role": "assistant", "content": reply_for_transcript}));
                }
            }
        }

        // v5.5.8 context hygiene: shrink stale tool results at the TURN BOUNDARY
        // (never mid-stream — see context_hygiene module docs) and persist the
        // shrunk transcript as the new canonical prefix so the next turn starts
        // smaller with zero extra eviction. No post-turn LLM calls are spawned
        // after the final turn finishes (metadata is emitted inline via
        // `[[CHAT_META: ...]]` during the first turn).
        if final_transcript_saved {
            let clearing_enabled = self
                .db
                .get_setting("agent_tool_result_clearing")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if clearing_enabled {
                let shrunk = context_hygiene::clear_stale_tool_results(self, cid, &messages);
                self.save_live_transcript(cid, &shrunk);
                if upstream["type"].as_str() == Some("llama_cpp") {
                    crate::llama_slots::clear_conversation_slots(&self.db, cid).await;
                }
            } else {
                self.save_live_transcript(cid, &messages);
                if upstream["type"].as_str() == Some("llama_cpp") {
                    let save_res = crate::llama_slots::save_conversation_slot_for(
                        &self.db,
                        &self.http,
                        cid,
                        0,
                        &reasoning_level,
                    )
                    .await;
                    if save_res["ok"].as_bool() != Some(true) {
                        let est_n = (last_prompt_tokens + last_completion_tokens).max(0) as u64;
                        crate::llama_slots::record_slot_0_turn_completed(&self.db, cid, est_n)
                            .await;
                    }
                }
            }
        } else if subagent_run_id.is_empty() && final_status != "done" {
            // PREFIX INVARIANT: a cancelled or errored turn did NOT commit to
            // `live_transcript:{cid}`; leave the prior committed transcript
            // intact so the next prompt never rewrites earlier context.
            tracing::debug!(
                cid = %cid,
                status = %final_status,
                "preserving existing live_transcript after non-done turn"
            );
        }

        if subagent_run_id.is_empty()
            && final_status == "done"
            && !final_content.is_empty()
            && !interrupted_for_queue
            && !self.has_queued_prompt(cid)
        {
            self.send_turn_done_push(cid, &final_content, &meta_ctx.meta_summary)
                .await;
        }

        let next_queued = {
            let mut turns_guard = lock_unpoison(&self.turns);
            let mut g = lock_unpoison(turn);
            if subagent_run_id.is_empty() && !g.file_changes.is_empty() {
                let fc = g.file_changes.clone();
                let ta: i64 = fc.iter().filter_map(|f| f["added"].as_i64()).sum();
                let tr: i64 = fc.iter().filter_map(|f| f["removed"].as_i64()).sum();
                let prompt_snip = truncate_chars(prompt, 140);
                g.emit(
                    "file_changes",
                    json!({"files": fc, "total_added": ta, "total_removed": tr, "prompt": prompt_snip}),
                );
            }
            g.done = true;
            let stop_reason = if g.interrupted_for_queue {
                "steered"
            } else {
                "end_turn"
            };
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
            let cur_gen = g.gen;
            let was_cancelled = g.cancelled;
            // Release heavy snapshot/history buffers once a top-level turn is settled.
            // Subagent turns keep file_snapshots until `subagents.rs` merges them into the parent turn.
            if subagent_run_id.is_empty() {
                g.file_snapshots.clear();
                g.file_snapshots.shrink_to_fit();
            }
            if g.history.len() > DONE_HISTORY_CAP {
                let drop_n = g.history.len() - DONE_HISTORY_CAP;
                g.history.drain(..drop_n);
                g.history.shrink_to_fit();
            }
            done_guard.disarm();
            drop(g);

            if !was_cancelled
                && subagent_run_id.is_empty()
                && turns_guard
                    .get(cid)
                    .map(|t| Arc::ptr_eq(t, turn))
                    .unwrap_or(false)
            {
                let next_item = {
                    let mut qs = lock_unpoison(&self.queues);
                    let item = qs.get_mut(cid).and_then(|q| q.pop_front());
                    if qs.get(cid).map(|q| q.is_empty()).unwrap_or(false) {
                        qs.remove(cid);
                    }
                    item
                };
                if let Some((next_prompt, next_compact)) = next_item {
                    let next_gen = {
                        let mut gens = lock_unpoison(&self.turn_gens);
                        let n = gens.get(cid).copied().unwrap_or(cur_gen) + 1;
                        gens.insert(cid.to_string(), n);
                        n
                    };
                    let new_turn = Arc::new(Mutex::new(LiveTurn::new(
                        cid,
                        next_gen,
                        &next_prompt,
                        next_compact,
                    )));
                    turns_guard.insert(cid.to_string(), new_turn.clone());
                    Some((next_prompt, next_compact, new_turn))
                } else {
                    None
                }
            } else {
                None
            }
        };
        next_queued
    }

    /// Execute every tool call of one streamed step: pre-launch the parallel-
    /// safe prefix (read-only FS tools, auto-approved MCP calls, read-only
    /// subagents), then walk the calls in order — approval-gating mutating
    /// calls, and recording each result into the live turn and the request
    /// transcript.
    async fn process_step_tool_calls(
        self: &Arc<Self>,
        ctx: &TurnRunCtx<'_>,
        step: &StepOutcome,
        messages: &mut Vec<Value>,
        active_bg_cmds: &mut HashMap<String, String>,
        bg_shell_states: &mut HashMap<String, PreShellFileState>,
        steps_since_plan_update: &mut u32,
    ) {
        messages.push(json!({
            "role": "assistant",
            "content": if step.text.is_empty() { Value::Null } else { json!(step.text) },
            "tool_calls": step.tool_calls,
        }));

        // Pre-launch parallel-safe `invoke_subagent` calls when auto-approved (yolo mode or ReadOnly: true),
        // skipping past non-mutating plan bookkeeping and read-only calls, and stopping before any
        // mutating, interactive, or approval-required call so ordering guarantees stay intact.
        let mut prelaunched_subs: HashMap<usize, (String, usize, f64)> = HashMap::new();
        if ctx.allow_subagents {
            struct PrelaunchSubCall {
                idx: usize,
                tc_id: String,
                args_val: Value,
                prompt: String,
                role: String,
                model: String,
                ws: String,
                read_only: bool,
            }
            let mut sub_calls_to_launch: Vec<PrelaunchSubCall> = Vec::new();
            let sub_needs_approval_global = needs_approval(&ctx.approval_mode, "invoke_subagent");
            for (idx, tc) in step.tool_calls.iter().enumerate() {
                let fn_name = tc["function"]["name"].as_str().unwrap_or("");
                let low = fn_name.to_ascii_lowercase();
                if low == "invoke_subagent" {
                    let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                    let Ok(args_val) = serde_json::from_str::<Value>(args_str) else {
                        continue;
                    };
                    let (sub_prompt, sub_role, sub_model, sub_ws, sub_ro) =
                        parse_subagent_call_args(&args_val, &ctx.workspace);
                    if sub_needs_approval_global && !sub_ro {
                        break;
                    }
                    if sub_prompt.is_empty() {
                        continue;
                    }
                    let tc_id = tc["id"].as_str().unwrap_or("call_1").to_string();
                    sub_calls_to_launch.push(PrelaunchSubCall {
                        idx,
                        tc_id,
                        args_val,
                        prompt: sub_prompt,
                        role: sub_role,
                        model: sub_model,
                        ws: sub_ws,
                        read_only: sub_ro,
                    });
                } else if is_plan_bookkeeping_tool(&low)
                    || (!ctx.orchestrator_only
                        && (is_parallel_read_fs_tool(&low)
                            || (!ctx.read_only
                                && ctx.mcp_map.contains_key(fn_name)
                                && !needs_approval(&ctx.approval_mode, fn_name))))
                {
                    continue;
                } else {
                    break;
                }
            }
            if !sub_calls_to_launch.is_empty() {
                let batch_id = if sub_calls_to_launch.len() > 1 {
                    Uuid::new_v4().simple().to_string()[..12].to_string()
                } else {
                    String::new()
                };
                for sc in sub_calls_to_launch {
                    if let Ok(run) = self.launch_subagent(
                        ctx.cid,
                        &sc.prompt,
                        &sc.role,
                        &batch_id,
                        &sc.role,
                        &sc.model,
                        &sc.ws,
                        sc.read_only,
                    ) {
                        let rid = run["id"].as_str().unwrap_or("").to_string();
                        let started = now_ts();
                        let tool_entry_idx = {
                            let mut g = lock_unpoison(ctx.turn);
                            g.running_tools += 1;
                            g.tools.push(json!({
                                "id": sc.tc_id,
                                "subagent_run_id": rid,
                                "name": "invoke_subagent",
                                "args": sc.args_val,
                                "status": "running",
                                "result": "",
                                "error": "",
                            }));
                            let t_idx = g.tools.len() - 1;
                            let ev_entry = g.tools[t_idx].clone();
                            g.emit("tool_call", ev_entry);
                            t_idx
                        };
                        prelaunched_subs.insert(sc.idx, (rid, tool_entry_idx, started));
                    }
                }
            }
        }

        // Pre-spawn parallel-safe non-subagent tool calls when 2+ calls are in the
        // same step, skipping past plan bookkeeping (`update_steps`/`get_steps`) and stopping
        // immediately before any mutating or approval-required call so read-after-write
        // ordering and approval prompts are strictly preserved.
        type ParallelToolJoin =
            JoinHandle<(String, String, Option<String>, Option<PreShellFileState>)>;
        let mut prelaunched_parallel: HashMap<usize, (usize, ParallelToolJoin)> = HashMap::new();
        if step.tool_calls.len() > 1 && !ctx.orchestrator_only {
            for (idx, tc) in step.tool_calls.iter().enumerate() {
                if prelaunched_subs.contains_key(&idx) {
                    continue;
                }
                let tc_id = tc["id"].as_str().unwrap_or("call_1").to_string();
                let fn_name = tc["function"]["name"]
                    .as_str()
                    .unwrap_or("tool")
                    .to_string();
                let low = fn_name.to_ascii_lowercase();
                if is_plan_bookkeeping_tool(&low) {
                    continue;
                }
                let is_mcp = !ctx.read_only
                    && ctx.mcp_map.contains_key(&fn_name)
                    && !needs_approval(&ctx.approval_mode, &fn_name);
                let is_parallel_fs = is_parallel_read_fs_tool(&low)
                    || (low == "run_command" && !needs_approval(&ctx.approval_mode, &fn_name));
                if !is_mcp && !is_parallel_fs {
                    break;
                }
                let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let Ok(args_val) = (if args_str.trim().is_empty() {
                    Ok(json!({}))
                } else {
                    serde_json::from_str::<Value>(args_str)
                }) else {
                    continue;
                };
                let tool_entry_idx = {
                    let mut g = lock_unpoison(ctx.turn);
                    g.running_tools += 1;
                    g.tools.push(json!({
                        "id": tc_id,
                        "name": fn_name,
                        "args": args_val,
                        "status": "running",
                        "result": "",
                        "error": "",
                    }));
                    let t_idx = g.tools.len() - 1;
                    let ev_entry = g.tools[t_idx].clone();
                    g.emit("tool_call", ev_entry);
                    t_idx
                };
                if let Some(mcp_spec) = ctx.mcp_map.get(&fn_name).cloned() {
                    let http_c = self.http.clone();
                    let args_c = args_val.clone();
                    let handle = tokio::spawn(async move {
                        let out = crate::mcp::call_mcp_tool(&http_c, &mcp_spec, args_c).await;
                        let err = if is_tool_error_output(&out) {
                            out.clone()
                        } else {
                            String::new()
                        };
                        (out, err, None, None)
                    });
                    prelaunched_parallel.insert(idx, (tool_entry_idx, handle));
                } else {
                    let def_tid = lock_unpoison(&self.term_lru).get(ctx.cid).cloned();
                    let ws_clone = ctx.workspace.clone();
                    let pool = self.shell_pool.clone();
                    let fn_clone = fn_name.clone();
                    let args_clone = args_val.clone();
                    let db_dir_clone = self.db.db_dir().to_path_buf();
                    let allow_outside = ctx.allow_outside_reads;
                    let read_only = ctx.read_only;
                    let is_run_cmd = fn_name.eq_ignore_ascii_case("run_command");
                    let turn_id = lock_unpoison(ctx.turn).turn_id.clone();
                    let is_shell_tool = matches!(
                        fn_name.to_ascii_lowercase().as_str(),
                        "run_command" | "command_status" | "send_command_input"
                    );
                    let turn_scope = if is_shell_tool {
                        Some(TurnShellScope::new(&pool, &turn_id).with_owner_scope(ctx.cid))
                    } else {
                        None
                    };
                    let handle = tokio::spawn(async move {
                        let (out, used_tid, pre_shell) = tokio::task::spawn_blocking(move || {
                            let mut turn_scope = turn_scope;
                            let pre_shell = if is_run_cmd && !read_only {
                                let cmd_str = args_clone["CommandLine"]
                                    .as_str()
                                    .or_else(|| args_clone["command"].as_str())
                                    .or_else(|| args_clone["cmd"].as_str())
                                    .unwrap_or("");
                                let cwd_opt = args_clone["Cwd"]
                                    .as_str()
                                    .or_else(|| args_clone["cwd"].as_str());
                                Some(crate::tools::capture_pre_shell_state(
                                    cmd_str, &ws_clone, cwd_opt,
                                ))
                            } else {
                                None
                            };
                            let (out, used_tid) =
                                crate::tools::execute_sync_fs_tool_with_turn_scope(
                                    &fn_clone,
                                    &args_clone,
                                    &ws_clone,
                                    allow_outside,
                                    read_only,
                                    &pool,
                                    def_tid.as_deref(),
                                    Some(&db_dir_clone),
                                    turn_scope.as_mut(),
                                );
                            drop(turn_scope);
                            (out, used_tid, pre_shell)
                        })
                        .await
                        .unwrap_or_else(|e| (format!("Tool panicked: {e}"), None, None));
                        let err = if is_tool_error_output(&out) {
                            out.clone()
                        } else {
                            String::new()
                        };
                        (out, err, used_tid, pre_shell)
                    });
                    prelaunched_parallel.insert(idx, (tool_entry_idx, handle));
                }
            }
        }

        let mut step_called_update_steps = false;
        for (tc_pos, tc) in step.tool_calls.iter().enumerate() {
            let (is_cancelled, is_steered) = {
                let g = lock_unpoison(ctx.turn);
                (g.cancelled, g.interrupted_for_queue)
            };
            if is_cancelled || is_steered {
                let reason = if is_cancelled {
                    "Cancelled by user."
                } else {
                    "Interrupted by queued message."
                };
                let remaining_handles: Vec<(usize, ParallelToolJoin)> =
                    prelaunched_parallel.drain().map(|(_, v)| v).collect();
                for (_, h) in &remaining_handles {
                    h.abort();
                }
                let remaining_subs: Vec<(String, usize, f64)> =
                    prelaunched_subs.drain().map(|(_, v)| v).collect();
                for (rid, _, _) in &remaining_subs {
                    self.cancel_subagent(rid);
                }
                let mut g = lock_unpoison(ctx.turn);
                for (t_idx, _) in remaining_handles {
                    g.running_tools = g.running_tools.saturating_sub(1);
                    if t_idx < g.tools.len() {
                        g.tools[t_idx]["status"] = json!("error");
                        g.tools[t_idx]["error"] = json!(reason);
                        let emitted = g.tools[t_idx].clone();
                        g.emit("tool_result", emitted);
                    }
                }
                for (_, t_idx, _) in remaining_subs {
                    g.running_tools = g.running_tools.saturating_sub(1);
                    if t_idx < g.tools.len() {
                        g.tools[t_idx]["status"] = json!("error");
                        g.tools[t_idx]["error"] = json!(reason);
                        let emitted = g.tools[t_idx].clone();
                        g.emit("tool_result", emitted);
                    }
                }
                break;
            }
            let tc_id = tc["id"].as_str().unwrap_or("call_1").to_string();
            let fn_name = tc["function"]["name"]
                .as_str()
                .unwrap_or("tool")
                .to_string();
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

            let prelaunched = prelaunched_subs.remove(&tc_pos);
            let prelaunched_par = prelaunched_parallel.remove(&tc_pos);
            let tool_entry_idx = if let Some((_, existing_idx, _)) = &prelaunched {
                *existing_idx
            } else if let Some((existing_idx, _)) = &prelaunched_par {
                *existing_idx
            } else {
                let mut g = lock_unpoison(ctx.turn);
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

            if !ctx.subagent_run_id.is_empty() {
                let target_hint = args_val
                    .get("path")
                    .or_else(|| args_val.get("Path"))
                    .or_else(|| args_val.get("file_path"))
                    .or_else(|| args_val.get("Query"))
                    .or_else(|| args_val.get("Pattern"))
                    .or_else(|| args_val.get("toolSummary"))
                    .or_else(|| args_val.get("CommandLine"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().rsplit('/').next().unwrap_or(s.trim()))
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_chars(s, 36));
                let stage_msg = match target_hint {
                    Some(h) => format!("Running {fn_name} ({h})…"),
                    None => format!("Running {fn_name}…"),
                };
                self.update_subagent_stage(ctx.subagent_run_id, &stage_msg);
            }

            let sub_ro_auto = fn_name.eq_ignore_ascii_case("invoke_subagent")
                && args_val["ReadOnly"]
                    .as_bool()
                    .or_else(|| args_val["read_only"].as_bool())
                    .unwrap_or(false);
            let approved = if prelaunched.is_some()
                || prelaunched_par.is_some()
                || (ctx.orchestrator_only && !fn_name.eq_ignore_ascii_case("invoke_subagent"))
                || sub_ro_auto
            {
                true
            } else if parse_err.is_some() {
                false
            } else if (ctx.review_file_edits && is_file_modify_tool(&fn_name))
                || needs_approval(&ctx.approval_mode, &fn_name)
            {
                let diff = crate::tools::compute_approval_diff_with_policy(
                    &fn_name,
                    &args_val,
                    &ctx.workspace,
                    ctx.allow_outside_reads,
                    Some(self.db.db_dir()),
                );
                self.request_approval(ctx.cid, ctx.turn, &fn_name, &args_val, &diff)
                    .await
            } else {
                true
            };

            let mut tool_err = String::new();
            let mut sub_meta: Option<(String, u64, f64)> = None;
            let tool_result = if let Some((rid, _, started)) = prelaunched {
                let res = self
                    .wait_for_subagent_run(ctx.turn, &rid, &mut tool_err)
                    .await;
                let dur = (now_ts() - started).max(0.0);
                let toks = self
                    .db
                    .subagent_run_get(&rid)
                    .and_then(|r| r["tokens"].as_u64())
                    .unwrap_or(0);
                sub_meta = Some((rid, toks, dur));
                res
            } else if let Some((_, handle)) = prelaunched_par {
                let mut handle = handle;
                let (out, err, used_tid, pre_shell) = tokio::select! {
                    _ = wait_turn_cancel(ctx.turn) => {
                        handle.abort();
                        let msg = if lock_unpoison(ctx.turn).cancelled {
                            "Cancelled by user."
                        } else {
                            "Interrupted for queued message."
                        };
                        (msg.to_string(), msg.to_string(), None, None)
                    }
                    res = &mut handle => res.unwrap_or_else(|e| {
                        (
                            format!("Error: tool panicked: {e}"),
                            format!("Tool panicked: {e}"),
                            None,
                            None,
                        )
                    }),
                };
                if let Some(tid) = used_tid {
                    lock_unpoison(&self.term_lru).insert(ctx.cid.to_string(), tid);
                }
                self.handle_shell_tool_post_exec(
                    ctx,
                    &fn_name,
                    &args_val,
                    &out,
                    pre_shell,
                    (active_bg_cmds, bg_shell_states),
                )
                .await;
                tool_err = err;
                out
            } else if let Some(perr) = parse_err {
                tool_err = perr.clone();
                perr
            } else if !approved {
                tool_err = "Tool execution denied by user.".to_string();
                "Denied by user.".to_string()
            } else {
                self.record_pre_write_snapshot_and_backup(ctx, &fn_name, &args_val);
                let mut track = ToolStepTrack {
                    active_bg_cmds,
                    bg_shell_states,
                    step_called_update_steps: &mut step_called_update_steps,
                    steps_since_plan_update,
                    tool_err: &mut tool_err,
                    tool_entry_idx,
                    sub_meta: &mut sub_meta,
                };
                self.execute_tool_call_item(ctx, &tc_id, &fn_name, &args_val, &mut track)
                    .await
            };

            if is_file_modify_tool(&fn_name) && tool_err.is_empty() {
                self.refresh_turn_file_changes(ctx.turn, &ctx.workspace)
                    .await;
            }

            self.finalize_tool_call_entry(
                ctx,
                &tc_id,
                &fn_name,
                &args_val,
                tool_entry_idx,
                tool_result,
                tool_err,
                sub_meta,
                messages,
            )
            .await;
        }

        self.maybe_append_plan_sync_reminder(
            ctx,
            step_called_update_steps,
            steps_since_plan_update,
            messages,
        );
    }
}

use uuid::Uuid;
