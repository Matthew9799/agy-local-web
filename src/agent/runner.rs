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
use crate::strata::ensure_loaded;
use crate::tools::{
    activate_deferred_tools, builtin_tool_schemas, detect_leaked_tool_call,
    extract_leaked_tool_calls, finalize_steps, format_plan_status, is_complete_step_status,
    is_file_modify_tool, is_unknown_tool_result, needs_approval, parse_unknown_tool_name,
    partition_mcp_tools, truncate_chars, PreShellFileState, MCP_SEARCH_TOOL_NAME,
};
use crate::util::{lock_unpoison, now_ts};

use super::context_hygiene;
use super::live_turn::LiveTurn;
use super::live_turn::LiveTurnOverlay;
use super::llm::{StepOutcome, StreamStepMetaCtx};
use super::prompt::{COMPACTION_PROTOCOL, COMPACT_MARKER};
use super::runner_approvals::ActiveTurnGuard;
use super::runner_common::{
    is_parallel_read_fs_tool, is_plan_bookkeeping_tool, is_tool_error_output,
    parse_subagent_call_args, DeferredTurnState, ToolStepTrack, TurnRunCtx, MAX_TERM_LRU,
};
use super::runner_context::plan_cold_start;
use super::runner_recovery::{
    deferred_dead_end_result, is_context_overflow_error, is_dangling_colon_text, TurnLoopState,
};
use super::sanitize::{
    clean_push_text, contains_leaked_meta_tag, strip_chat_meta_tags,
    strip_complete_leaked_calls_from_turn, strip_leaked_tool_call_from_turn,
};
use super::transcript::{estimate_messages_tokens, prepare_continuation_messages};
use super::AgentManager;

const MAX_CONV_LOCKS: usize = 512;
const MAX_LIVE_TRANSCRIPTS: usize = 128;
const MAX_TURN_GENS: usize = 1024;
const MAX_WF_CANCELLED: usize = 256;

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
            if !g.done {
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
                gens.clear();
            }
            gens.insert(cid.to_string(), next);
            next
        };

        let turn = Arc::new(Mutex::new(LiveTurn::new(cid, gen, &prompt, force_compact)));
        turns_guard.insert(cid.to_string(), turn.clone());
        drop(turns_guard);

        let this = self.clone();
        let cid_s = cid.to_string();
        let handle = tokio::spawn(async move {
            this.drive_conversation_turns(cid_s, turn).await;
        });
        (false, Some(handle))
    }

    pub fn cancel_turn(&self, cid: &str) -> bool {
        lock_unpoison(&self.queues).remove(cid);
        let mut canceled_any = false;
        if let Some(t) = lock_unpoison(&self.turns).get(cid).cloned() {
            let mut g = lock_unpoison(&t);
            if !g.done {
                g.cancelled = true;
                g.cancel_notify.notify_waiters();
                canceled_any = true;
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
        self.cancel_turn(cid);
        self.invalidate_live_transcript(cid);
        lock_unpoison(&self.conv_locks).remove(cid);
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

            if let Some((next_prompt, next_compact, next_turn)) = queued_next {
                let _ = (next_prompt, next_compact);
                current_turn = next_turn;
                let _ = gen;
                continue;
            }
            break;
        }
    }

    async fn ensure_strata_model_loaded(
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
        if self.helper_llm_inflight.load(Ordering::SeqCst) == 0 {
            let mut load_cfg = cfg.clone();
            if !selected_model.is_empty()
                && load_cfg.get("strata").and_then(|v| v.as_object()).is_some()
            {
                load_cfg["strata"]["model"] = json!(selected_model);
            }
            {
                let mut g = lock_unpoison(turn);
                let phase = json!({"stage": "loading", "detail": format!("Loading {display_model} on Strata…")});
                g.status_phase = Some(phase.clone());
                g.emit("status", phase);
            }
            if let Err(e) = ensure_loaded(&self.http, &load_cfg).await {
                let mut g = lock_unpoison(turn);
                g.emit(
                    "status",
                    json!({"stage": "warn", "detail": format!("Strata notice: {e}")}),
                );
            } else {
                *upstream = get_provider_upstream(&load_cfg);
            }
        } else {
            tracing::info!("turn start: helper LLM call still in flight; skipping Strata load probe to protect KV slot");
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
            self.load_live_transcript(cid)
                .and_then(|prior| prepare_continuation_messages(&prior, system_prompt, prompt))
        } else {
            None
        };
        if let Some(cont) = warm_messages {
            return cont;
        }

        let all_db_msgs = self.db.get_messages(cid);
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
        let _conv_lock = if subagent_run_id.is_empty() {
            Some(self.conv_lock(cid).lock_owned().await)
        } else {
            None
        };

        let Some(conv) = self.db.get_conversation(cid) else {
            let mut g = lock_unpoison(turn);
            g.emit("error", json!({"message": "Conversation not found"}));
            g.done = true;
            g.emit("turn_end", json!({"status": "error"}));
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

        if conn_type == "strata" {
            self.ensure_strata_model_loaded(
                turn,
                &cfg,
                &mut upstream,
                selected_model,
                &display_model,
            )
            .await;
        }

        if force_compact {
            lock_unpoison(turn).emit(
                "compaction",
                json!({"active": true, "mode": "manual", "detail": "Compacting conversation state…"}),
            );
            self.perform_compaction(cid, &upstream).await;
            lock_unpoison(turn).emit("compaction", json!({"active": false, "mode": "manual"}));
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

        {
            let mut g = lock_unpoison(turn);
            let persisted = self.db.plan_steps_get(cid);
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
        let mcp_tools =
            crate::mcp::discover_enabled_mcp_tools(&self.http, &self.db, &selected_mcp_ids).await;
        let mcp_map: HashMap<String, crate::mcp::McpToolSpec> = mcp_tools
            .iter()
            .map(|t| (t.exposed_name.clone(), t.clone()))
            .collect();

        let allow_subagents = subagent_run_id.is_empty() && self.native_subagents_enabled();
        let orchestrator_only = allow_subagents && self.orchestrator_only_enabled();

        // v5.5.8 lazy tool loading ("Tools Tax" mitigation): when more than
        // TOOLS_TAX_THRESHOLD MCP tools are attached, advertise only a compact
        // catalog via the `mcp_search` tool and load full schemas on demand.
        // The catalog is decided once per turn BEFORE any request is built;
        // v5.6.0 adds on-demand schema activation (see `activate_deferred_tools`)
        // so a tool matched by `mcp_search` can actually be CALLED afterwards —
        // its full schema is appended to the request's tool set from the next
        // step onward instead of silently dead-ending at discovery.
        //
        // v5.6.8: deferred activations are persisted per conversation (settings
        // key `deferred_tools:{cid}`, activation order preserved) and re-seeded
        // at turn start, so the next turn re-advertises the SAME tools array the
        // engine already cached. Tools render AHEAD of messages in the prompt,
        // so a tools array that shrinks back to the base set at the turn
        // boundary would force a full re-prefill (0 KV tokens reused) — the
        // root cause of the occasional post-turn re-evaluation (FINDINGS.md 5.1).
        let deferred_threshold = cfg["agent"]["mcp_defer_threshold"]
            .as_i64()
            .filter(|t| *t >= 4)
            .unwrap_or(10) as usize;
        let mut deferred_catalog: Vec<crate::tools::DeferredToolEntry> = if mcp_tools.len()
            > deferred_threshold
            && cfg["agent"]["mcp_defer_enabled"].as_bool().unwrap_or(true)
        {
            let all_names: Vec<String> = mcp_tools.iter().map(|t| t.exposed_name.clone()).collect();
            let (_eager, deferred) = partition_mcp_tools(&mcp_tools, &all_names);
            deferred
        } else {
            Vec::new()
        };
        // v5.6.8: re-seed persisted activations (top-level turns only — subagent
        // turns start fresh and have no warm KV prefix to protect). Seeding only
        // happens while lazy deferral is active; names that are no longer
        // discoverable are dropped silently, and the next persist writes back
        // only what this turn can still resolve (converges on the live set).
        let mut deferred_seeded: Vec<String> = Vec::new();
        let mut deferred_schemas: Vec<Value> = Vec::new();
        if subagent_run_id.is_empty() && !deferred_catalog.is_empty() {
            for name in self.get_deferred_tools_state(cid) {
                if name.is_empty() || name == MCP_SEARCH_TOOL_NAME {
                    continue;
                }
                if let Some(pos) = deferred_catalog
                    .iter()
                    .position(|d| d.exposed_name.eq_ignore_ascii_case(&name))
                {
                    deferred_catalog.remove(pos);
                }
                if let Some(spec) = mcp_tools.iter().find(|t| t.exposed_name == name) {
                    deferred_schemas.push(spec.openai_schema.clone());
                    deferred_seeded.push(name);
                }
            }
            if !deferred_seeded.is_empty() {
                tracing::info!(
                    cid = cid,
                    n = deferred_seeded.len(),
                    "re-seeded persisted deferred MCP activations (KV-prefix stability)"
                );
            }
        }
        let deferred_state: Arc<Mutex<DeferredTurnState>> = Arc::new(Mutex::new((
            std::mem::take(&mut deferred_catalog),
            deferred_seeded,
            deferred_schemas,
        )));
        // v5.7.1: deferral stays "active" for the turn whenever anything is
        // still deferred OR anything was re-seeded. Gating on the catalog alone
        // breaks the all-seeded case: an empty remaining catalog would fall
        // into the eager branch, dropping `mcp_search` AND advertising the
        // seeded schemas twice (eager + appended `ds.2` on each step) — the
        // exact tools-array churn the KV-prefix stability work prevents.
        let deferral_active = {
            let ds = lock_unpoison(&deferred_state);
            !ds.0.is_empty() || !ds.1.is_empty()
        };
        let tool_schemas = if deferral_active {
            // Build schemas with the eager MCP tools only, then append the
            // `mcp_search` gateway tool whose result carries the deferred catalog.
            // v5.7.1: the eager set ALSO excludes the re-seeded names — they are
            // appended (in activation order) from the deferred state on every
            // step, so including them here would duplicate them in the tools
            // array and break the byte-identity the KV prefix needs.
            let eager_mcp: Vec<crate::mcp::McpToolSpec> = mcp_tools
                .iter()
                .filter(|t| {
                    let ds = lock_unpoison(&deferred_state);
                    !ds.0.iter().any(|d| d.exposed_name == t.exposed_name)
                        && !ds.1.iter().any(|n| n == &t.exposed_name)
                })
                .cloned()
                .collect();
            let mut tools = builtin_tool_schemas(
                read_only,
                allow_subagents,
                subagent_run_id.is_empty(),
                orchestrator_only,
                &eager_mcp,
            );
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": MCP_SEARCH_TOOL_NAME,
                    "description": "Search the catalog of lazily-loaded MCP tools by keyword. Returns matching tool names and descriptions. MANDATORY CONTRACT: if you need an MCP capability (web, email, notes, domain integrations), search here FIRST before any other approach. If the tool exists in the results, call it BY ITS EXPOSED NAME — do not emulate it with run_command. If it does not exist after searching, revert to command-line tools.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string", "description": "Keyword(s) describing the capability needed"}
                        },
                        "required": ["query"]
                    }
                }
            }));
            tools
        } else {
            builtin_tool_schemas(
                read_only,
                allow_subagents,
                subagent_run_id.is_empty(),
                orchestrator_only,
                &mcp_tools,
            )
        };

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
            deferred_state: deferred_state.clone(),
            mcp_all: mcp_tools.clone(),
            prompt,
            assistant_msg_id: assistant_msg_id.clone(),
            subagent_run_id,
        };

        let mut messages = self.build_initial_turn_messages(
            &run_ctx,
            &system_prompt,
            &user_msg_id,
            compaction_limit,
        );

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
        let model_id = upstream["model"].as_str().unwrap_or("default").to_string();

        let mut total_prompt_tokens = 0i64;
        let mut total_completion_tokens = 0i64;
        let mut last_prompt_tokens = 0i64;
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
        };

        let mut step_iter: u32 = 0;
        loop {
            step_iter += 1;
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

            if (last_prompt_tokens as usize >= compaction_limit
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

            let notice_pending = lock_unpoison(turn).loop_notice_pending;
            if notice_pending && !is_gemini {
                {
                    let mut g = lock_unpoison(turn);
                    g.loop_notice_pending = false;
                    g.loop_detector.reset();
                }
                tracing::info!(
                    cid = cid,
                    step = step_iter,
                    "injecting LOOP-RECOVERY notice after detected thinking loop"
                );
                messages.push(json!({"role": "user", "content": super::LOOP_RESTART_NOTICE}));
            }

            // v5.6.0: re-derive the advertised tool set each step so schemas
            // activated on demand (after an `mcp_search` + call) are included
            // from the next request onward. No-op when nothing was activated.
            let tool_schemas = {
                let ds = lock_unpoison(&run_ctx.deferred_state);
                if ds.2.is_empty() {
                    tool_schemas.clone()
                } else {
                    let mut tools = tool_schemas.clone();
                    tools.extend(ds.2.iter().cloned());
                    tools
                }
            };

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
                    &extra_headers,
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

            total_prompt_tokens += step.prompt_tokens;
            total_completion_tokens += step.completion_tokens;
            if step.prompt_tokens > 0 {
                last_prompt_tokens = step.prompt_tokens;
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
                g.emit(
                    "usage",
                    json!({
                        "prompt_tokens": step.prompt_tokens,
                        "completion_tokens": step.completion_tokens,
                        "total_tokens": step.prompt_tokens + step.completion_tokens,
                    }),
                );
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
                if low.contains("<tool_call>") && low.contains("</tool_call>") {
                    let mut g = lock_unpoison(turn);
                    strip_complete_leaked_calls_from_turn(&mut g);
                    let synced = g.content.clone();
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

        let (final_content, final_thinking, final_tools, final_steps) = {
            let mut g = lock_unpoison(turn);
            let fin_steps = finalize_steps(&g.steps, &final_status);
            if !fin_steps.is_empty() {
                g.steps = fin_steps.clone();
                g.emit("steps", json!({"steps": fin_steps}));
                let _ = self.db.plan_steps_set(cid, &fin_steps);
            }
            if !loop_error.is_empty() && g.content.is_empty() {
                g.content = format!("Error: {loop_error}");
            }
            if !g.content.is_empty() && contains_leaked_meta_tag(&g.content) {
                let cleaned = strip_chat_meta_tags(&g.content);
                if cleaned != g.content {
                    tracing::info!(
                        "stripped leaked CHAT_TITLE/CHAT_META/PLAN tag from final content"
                    );
                    g.content = cleaned;
                    let synced = g.content.clone();
                    g.emit("content_sync", json!({"content": synced}));
                }
            }
            let segments = g.build_live_segments();
            (
                g.content.clone(),
                g.thinking.clone(),
                g.tools.clone(),
                segments,
            )
        };

        let _ = self.db.update_message(
            &run_ctx.assistant_msg_id,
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

        let interrupted_for_queue = lock_unpoison(turn).interrupted_for_queue;
        // Persist the canonical transcript once at the turn boundary, ALWAYS
        // running the hygiene pass (clear stale tool results) first — the
        // shrunk array becomes the new canonical prefix. `save_live_transcript`
        // also sanitizes trailing dangling tool_calls, which the hygiene path
        // relies on; doing both in one write avoids the double-persist race.
        let final_transcript_saved = subagent_run_id.is_empty() && final_status == "done";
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

        // Keep the LLM sidebar summary fresh after every completed top-level
        // turn (background, deduped per conversation, best-effort). The very
        // first turn MUST produce a summary (the sidebar contract: summary is
        // the first metadata updated after message one), so force generation
        // even if a stale summary exists; later turns only backfill blanks.
        // (v5.5.10: now produced IN-CONTEXT by `send_turn_push`'s bookkeeping call —
        // a standalone one-shot here would evict the conversation's KV prefix.)
        let _ = is_first_user_msg;

        // v5.5.8 context hygiene: shrink stale tool results at the TURN BOUNDARY
        // (never mid-stream — see context_hygiene module docs) and persist the
        // shrunk transcript as the new canonical prefix so the next turn starts
        // smaller with zero extra eviction. The post-turn reflection one-shot runs
        // as a separate short request, so it cannot touch the conversation KV prefix.
        if final_transcript_saved {
            self.save_live_transcript_hygiene(cid, &messages);
            // v5.6.8: persist the FINAL advertised deferred-tool activation set
            // (seeded + newly activated this turn, in activation order) so the
            // next turn re-seeds the SAME tools array the engine just cached.
            // Without this the tools array would shrink back to the base set at
            // the boundary, invalidating the whole KV prefix (FINDINGS.md 5.1).
            let final_deferred_names: Vec<String> = {
                let ds = lock_unpoison(&run_ctx.deferred_state);
                ds.1.clone()
            };
            if !final_deferred_names.is_empty() {
                self.set_deferred_tools_state(cid, &final_deferred_names);
            }
            if context_hygiene::reflection_enabled(self) && !final_content.trim().is_empty() {
                // Curate from the turn's actual tool trajectory, not the final
                // reply text: lessons should be about what was DONE.
                let trajectory =
                    context_hygiene::build_turn_trajectory_digest(&messages, &final_content);
                let reflection_upstream = upstream.clone();
                let this = self.clone();
                let cid_r = cid.to_string();
                tokio::spawn(async move {
                    let prompt = context_hygiene::build_reflection_prompt(&trajectory);
                    if let Some(reply) = this
                        .one_shot_completion(&reflection_upstream, &prompt, 256)
                        .await
                    {
                        if let Some(lesson) = context_hygiene::parse_reflection_reply(&reply) {
                            context_hygiene::store_reflection_note(&this, &cid_r, &lesson);
                        }
                    }
                });
            }
        }

        if subagent_run_id.is_empty()
            && final_status == "done"
            && !final_content.is_empty()
            && !interrupted_for_queue
            && !self.has_queued_prompt(cid)
        {
            // The bookkeeping request MUST advertise the exact tool set of the
            // last streamed step (base + on-demand-activated deferred schemas).
            // Tools render ahead of the messages in the prompt, so any
            // difference invalidates the whole KV prefix (0 tokens reused).
            let push_tool_schemas = {
                let ds = lock_unpoison(&run_ctx.deferred_state);
                let mut tools = tool_schemas.clone();
                tools.extend(ds.2.iter().cloned());
                tools
            };
            self.send_turn_push(
                cid,
                &final_content,
                &upstream,
                &messages,
                &push_tool_schemas,
            )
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
    /// calls, repairing unadvertised deferred MCP calls, and recording each
    /// result into the live turn and the request transcript.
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

        // v5.6.0 on-demand schema activation: when this step called deferred
        // MCP tools by name (discovered via `mcp_search`), load their full
        // schemas now so the NEXT request advertises them. Before this, the
        // call executed but the schema was never advertised — a dead-end for
        // strict-schema clients and for the model itself on follow-up calls.
        {
            let mut requested: Vec<String> = Vec::new();
            for tc in step.tool_calls.iter() {
                let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                if ctx.mcp_map.contains_key(&name) && !requested.contains(&name) {
                    requested.push(name);
                }
            }
            if !requested.is_empty() {
                let mut guard = lock_unpoison(&ctx.deferred_state);
                let ds = &mut *guard;
                if !ds.0.is_empty() {
                    let loaded =
                        activate_deferred_tools(&mut ds.0, &mut ds.1, &ctx.mcp_all, &requested);
                    if !loaded.is_empty() {
                        ds.2.extend(loaded);
                        tracing::info!(
                            cid = ctx.cid,
                            tools = ?requested,
                            "activated deferred MCP tool schema(s) on call"
                        );
                    }
                }
            }
        }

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
                            || (ctx.mcp_map.contains_key(fn_name)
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
                let is_mcp = ctx.mcp_map.contains_key(&fn_name)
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
                    let handle = tokio::spawn(async move {
                        let (out, used_tid, pre_shell) = tokio::task::spawn_blocking(move || {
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
                            let (out, used_tid) = crate::tools::execute_sync_fs_tool(
                                &fn_clone,
                                &args_clone,
                                &ws_clone,
                                allow_outside,
                                read_only,
                                &pool,
                                def_tid.as_deref(),
                                Some(&db_dir_clone),
                            );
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
            let mut tool_result = if let Some((rid, _, started)) = prelaunched {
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
                let (out, err, used_tid, pre_shell) = handle.await.unwrap_or_else(|e| {
                    (
                        format!("Error: tool panicked: {e}"),
                        format!("Tool panicked: {e}"),
                        None,
                        None,
                    )
                });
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

            // v5.6.1 deferred-call repair: an `Unknown tool 'x'` result for a
            // name that the lazy-loading catalog knows about means the call
            // reached the runtime with no advertised schema (the v5.5.8
            // dead-end symptom). Replace the opaque error with the catalog
            // state + recovery instructions, and activate the schema now so
            // the NEXT request can actually carry it.
            if is_unknown_tool_result(&tool_result) {
                let unknown_name = parse_unknown_tool_name(&tool_result).unwrap_or_default();
                let known_deferred = {
                    let ds = lock_unpoison(&ctx.deferred_state);
                    !unknown_name.is_empty() && ds.0.iter().any(|d| d.exposed_name == unknown_name)
                };
                if known_deferred {
                    tracing::warn!(
                        cid = ctx.cid,
                        tool = %unknown_name,
                        "deferred MCP tool called without an advertised schema — repairing"
                    );
                    let repaired = {
                        let ds = lock_unpoison(&ctx.deferred_state);
                        deferred_dead_end_result(&unknown_name, &args_val, &ds.0, &ds.1)
                    };
                    {
                        let mut guard = lock_unpoison(&ctx.deferred_state);
                        let ds = &mut *guard;
                        let want = vec![unknown_name.clone()];
                        let loaded =
                            activate_deferred_tools(&mut ds.0, &mut ds.1, &ctx.mcp_all, &want);
                        ds.2.extend(loaded);
                    }
                    tool_result = repaired;
                    tool_err = format!(
                        "Error: deferred MCP tool `{unknown_name}` was called before its schema was advertised; schema activated for the next request."
                    );
                } else if unknown_name.is_empty() {
                    tool_result = format!(
                        "{tool_result}\n\nIf this is an MCP tool, call `mcp_search` to list the deferred catalog and use its exact exposed name."
                    );
                }
            }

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
