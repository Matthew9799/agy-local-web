//! Conversation turn queuing, multi-step tool loop orchestration, approval gating, and live turn cleanup.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::backups;
use crate::config::{get_default_workspace, load_config_cached};
use crate::mcp::{call_mcp_tool, discover_enabled_mcp_tools, McpToolSpec};
use crate::providers::{
    clean_model_display_name, get_internal_proxy_base_url, get_provider_upstream,
};
use crate::push::send_push;
use crate::strata::ensure_loaded;
use crate::tools::{
    activate_deferred_tools, apply_step_operations, auto_start_next_pending_step,
    build_file_diff_entry, builtin_tool_schemas, capture_pre_shell_state,
    collect_post_shell_changes, compute_approval_diff_with_policy, detect_leaked_tool_call,
    execute_share_file, execute_sync_fs_tool, extract_file_path_from_args,
    extract_leaked_tool_calls, file_modify_op, finalize_steps, format_ask_user_answer_result,
    format_plan_status, format_plan_sync_reminder, is_complete_step_status, is_file_modify_tool,
    is_unknown_tool_result, needs_approval, parse_ask_user_args, parse_step_operations,
    parse_unknown_tool_name, partition_mcp_tools, read_text_snapshot, search_deferred_tools,
    truncate_chars, DeferredToolEntry, PreShellFileState, DIFF_SNAPSHOT_MAX_BYTES,
    MCP_SEARCH_TOOL_NAME,
};
use crate::util::{lock_unpoison, now_ts};

use super::context_hygiene;
use super::live_turn::{LiveTurn, LiveTurnOverlay, PendingApproval, PendingQuestion};
use super::llm::{StepOutcome, StreamStepMetaCtx};
use super::prompt::{COMPACTION_PROTOCOL, COMPACT_MARKER, INITIAL_REQUEST_MARKER};
use super::sanitize::{
    clean_push_text, contains_leaked_meta_tag, strip_chat_meta_tags,
    strip_complete_leaked_calls_from_turn, strip_leaked_tool_call_from_turn,
};
use super::transcript::{
    build_resume_history_capped, estimate_messages_tokens, prepare_continuation_messages,
};
use super::AgentManager;

/// v5.6.0: per-turn mutable deferred-tool state shared across the turn loop:
/// - `0`: remaining deferred catalog entries (activated tools are removed)
/// - `1`: activated tool names (idempotence across repeated activations)
/// - `2`: full JSON schemas loaded on demand, appended to each request
type DeferredTurnState = (Vec<DeferredToolEntry>, Vec<String>, Vec<Value>);

struct TurnRunCtx<'a> {
    cid: &'a str,
    turn: &'a Arc<Mutex<LiveTurn>>,
    workspace: String,
    approval_mode: String,
    review_file_edits: bool,
    allow_outside_reads: bool,
    read_only: bool,
    allow_subagents: bool,
    orchestrator_only: bool,
    mcp_map: HashMap<String, McpToolSpec>,
    /// v5.6.0: mutable deferred-tool state shared across the whole turn.
    /// Mutex guard so `&mut` catalog updates are visible to every later step's
    /// request build (the tool set is re-derived per step from these fields):
    /// - `0`: remaining deferred catalog entries (activated tools are removed)
    /// - `1`: activated tool names (idempotence across repeated activations)
    /// - `2`: full JSON schemas loaded on demand, appended to each request
    deferred_state: Arc<Mutex<super::runner::DeferredTurnState>>,
    /// Full MCP tool specs for this turn — the source of schemas for
    /// on-demand activation of deferred tools.
    mcp_all: Vec<McpToolSpec>,
    prompt: &'a str,
    assistant_msg_id: String,
    subagent_run_id: &'a str,
}

const MAX_CONV_LOCKS: usize = 512;
const MAX_LIVE_TRANSCRIPTS: usize = 128;
const MAX_TURN_GENS: usize = 1024;
const MAX_TERM_LRU: usize = 256;
const MAX_WF_CANCELLED: usize = 256;

struct ActiveTurnGuard<'a>(&'a Mutex<usize>);

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        let mut cnt = lock_unpoison(self.0);
        *cnt = cnt.saturating_sub(1);
    }
}

struct ToolStepTrack<'a> {
    active_bg_cmds: &'a mut HashMap<String, String>,
    bg_shell_states: &'a mut HashMap<String, PreShellFileState>,
    step_called_update_steps: &'a mut bool,
    steps_since_plan_update: &'a mut u32,
    tool_err: &'a mut String,
    tool_entry_idx: usize,
    sub_meta: &'a mut Option<(String, u64, f64)>,
}

/// v5.6.1: result text returned to the model when a call targeted a deferred
/// MCP tool that was never advertised, so the runtime could not dispatch it.
///
/// The dead-end is NOT silent in the runtime anymore (v5.6.0 activates schemas
/// on demand), but a call can still arrive for a name the runtime has never
/// seen: the model invented/renamed it, or an upstream stack dropped the
/// unadvertised function and the name leaked through text recovery. Returning
/// the catalog state makes the failure self-describing instead of the bare
/// `Unknown tool 'x'`, and tells the model exactly how to recover.
/// Max deferred tools whose schemas `mcp_search` activates per call.
const MCP_SEARCH_ACTIVATE_LIMIT: usize = 5;

fn deferred_dead_end_result(fn_name: &str, args_val: &Value, ctx: &TurnRunCtx<'_>) -> String {
    let (catalog, activated, _) = &*lock_unpoison(&ctx.deferred_state);
    let requested = args_val
        .get("query")
        .or_else(|| args_val.get("Query"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let hits = match &requested {
        Some(q) => search_deferred_tools(catalog, q),
        None => search_deferred_tools(catalog, ""),
    };
    let catalog: Vec<String> = catalog.iter().map(|d| d.exposed_name.clone()).collect();
    let activated: Vec<String> = activated.clone();
    let mut out = format!(
        "Error: `{fn_name}` is not a callable tool — the runtime has no schema for it \
         (lazy MCP tools are only callable once their schema has been advertised)."
    );
    if let Some(q) = &requested {
        out.push_str(&format!(
            "\nCatalog search for `{q}` returned {} match(es): {}",
            hits.len(),
            if hits.is_empty() {
                "none".to_string()
            } else {
                hits.iter()
                    .map(|h| h["name"].as_str().unwrap_or("").to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
    }
    out.push_str(&format!(
        "\nDeferred catalog: {} | Already activated this turn: {}",
        if catalog.is_empty() {
            "(empty — nothing is deferred)".to_string()
        } else {
            catalog.join(", ")
        },
        if activated.is_empty() {
            "(none)".to_string()
        } else {
            activated.join(", ")
        }
    ));
    out.push_str(
        "\nRecovery: call the tool by its EXACT exposed name from the catalog, or \
         call `mcp_search` first to list the deferred catalog. Do not emulate an MCP \"\
         tool with run_command.",
    );
    out
}

fn is_tool_error_output(out: &str) -> bool {
    out.starts_with("Error:") || out.starts_with("Error ") || out.starts_with("Tool panicked:")
}

fn is_plan_bookkeeping_tool(low: &str) -> bool {
    matches!(low, "update_steps" | "get_steps")
}

fn is_parallel_read_fs_tool(low: &str) -> bool {
    matches!(
        low,
        "read_file"
            | "view_file"
            | "list_directory"
            | "list_dir"
            | "find_file"
            | "find_by_name"
            | "search_directory"
            | "grep_search"
            | "command_status"
    )
}

fn parse_subagent_call_args(
    args_val: &Value,
    default_ws: &str,
) -> (String, String, String, String, bool) {
    let sub_prompt = args_val["Prompt"]
        .as_str()
        .or_else(|| args_val["prompt"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let sub_role = args_val["Role"]
        .as_str()
        .or_else(|| args_val["role"].as_str())
        .unwrap_or("Researcher")
        .to_string();
    let sub_model = args_val["Model"]
        .as_str()
        .or_else(|| args_val["model"].as_str())
        .unwrap_or("")
        .to_string();
    let sub_ws = args_val["Workspace"]
        .as_str()
        .or_else(|| args_val["workspace"].as_str())
        .unwrap_or(default_ws)
        .to_string();
    let sub_ro = args_val["ReadOnly"]
        .as_bool()
        .or_else(|| args_val["read_only"].as_bool())
        .unwrap_or(false);
    (sub_prompt, sub_role, sub_model, sub_ws, sub_ro)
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

        let cold_start_cap = (compaction_limit / 4) * 3;
        let all_db_msgs = self.db.get_messages(cid);
        let root_msg_id = all_db_msgs
            .iter()
            .find(|m| m["role"].as_str() == Some("user"))
            .and_then(|m| m["id"].as_str().map(str::to_string));
        let mut exclude_ids: HashSet<String> = HashSet::from([assistant_msg_id.to_string()]);
        if !user_msg_id.is_empty() {
            exclude_ids.insert(user_msg_id.to_string());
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
        // v5.5.2: server-side plan-recall backstop — re-anchor the model on the
        // authoritative task card immediately after a compaction/resume so work
        // does not resume out of order.
        let plan_steps = self.db.plan_steps_get(cid);
        if !plan_steps.is_empty() {
            cold.push(json!({
                "role": "user",
                "content": format!(
                    "[PLAN RE-ANCHOR] Context was compacted/resumed. This is the authoritative persisted plan — work strictly in this row order and call `get_steps` if you need to confirm state:\n{}",
                    format_plan_status(&plan_steps)
                ),
                "hidden": 1,
            }));
        }
        cold.push(json!({"role": "user", "content": prompt}));
        cold
    }

    async fn wait_active_bg_commands(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        active_bg_cmds: &mut HashMap<String, String>,
    ) -> Option<String> {
        let summary_list: Vec<String> = active_bg_cmds
            .values()
            .map(|c| truncate_chars(c, 48))
            .collect();
        {
            let mut g = lock_unpoison(turn);
            let detail = format!("Waiting for running command: {}…", summary_list.join(", "));
            let phase = json!({"stage": "waiting_command", "detail": detail});
            g.status_phase = Some(phase.clone());
            g.emit("status", phase);
        }
        let cancel_notify = lock_unpoison(turn).cancel_notify.clone();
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
            return None;
        }
        let mut updates = Vec::new();
        let mut finished_ids = Vec::new();
        for (id, cmd) in active_bg_cmds.iter() {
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
                    if out.is_empty() {
                        "(no output yet)".to_string()
                    } else {
                        out
                    }
                ));
            } else {
                finished_ids.push(id.clone());
            }
        }
        for id in finished_ids {
            active_bg_cmds.remove(&id);
        }
        if updates.is_empty() {
            Some(String::new())
        } else {
            Some(format!(
                "System notice: Do NOT end this conversation while commands/tasks are still pending. Here is the updated status of your background command(s):\n\n{}\n\nInspect the results, wait with `command_status` if anything is still running, fix any failures, and complete the entire task wholistically.",
                updates.join("\n\n")
            ))
        }
    }

    pub(super) async fn record_changed_paths_into_turn(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        workspace: &str,
        entries: Vec<(String, Option<String>)>,
    ) {
        if entries.is_empty() {
            return;
        }
        {
            let mut g = lock_unpoison(turn);
            for (path_str, before_opt) in entries {
                if !g.file_snapshots.contains_key(&path_str) {
                    g.file_snapshots.insert(path_str.clone(), before_opt);
                    g.edited_file_order.push(path_str);
                }
            }
        }
        self.refresh_turn_file_changes(turn, workspace).await;
    }

    pub(super) async fn refresh_turn_file_changes(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        workspace: &str,
    ) {
        let (snapshots, order) = {
            let g = lock_unpoison(turn);
            if g.file_snapshots.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                let mut items: Vec<(String, Option<String>)> = g
                    .file_snapshots
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                items.sort_by_key(|(p, _)| {
                    g.edited_file_order
                        .iter()
                        .position(|o| o == p)
                        .unwrap_or(usize::MAX)
                });
                (items, g.edited_file_order.clone())
            }
        };
        if snapshots.is_empty() {
            let mut g = lock_unpoison(turn);
            g.file_changes.clear();
            return;
        }
        let ws_diff = workspace.to_string();
        let computed = tokio::task::spawn_blocking(move || {
            let mut entries = Vec::new();
            for (p_str, before) in snapshots {
                let p = Path::new(&p_str);
                let after = read_text_snapshot(p, DIFF_SNAPSHOT_MAX_BYTES);
                if before.is_some() && after.is_none() && p.is_file() {
                    // Existing file larger than DIFF_SNAPSHOT_MAX_BYTES: skip rather than misreporting as deleted.
                    continue;
                }
                if let Some(d) =
                    build_file_diff_entry(p, &ws_diff, before.as_deref(), after.as_deref())
                {
                    entries.push(d);
                }
            }
            entries.sort_by_key(|f| {
                let fp = f["path"].as_str().unwrap_or("");
                order.iter().position(|p| p == fp).unwrap_or(usize::MAX)
            });
            entries
        })
        .await
        .unwrap_or_default();

        let mut g = lock_unpoison(turn);
        g.file_changes = computed;
    }

    pub(super) async fn merge_subagent_file_changes(
        &self,
        parent_cid: &str,
        child_snapshots: HashMap<String, Option<String>>,
        child_order: Vec<String>,
    ) {
        if parent_cid.is_empty() || child_snapshots.is_empty() {
            return;
        }
        let Some(parent_turn) = lock_unpoison(&self.turns).get(parent_cid).cloned() else {
            return;
        };
        let parent_ws = self
            .db
            .get_conversation(parent_cid)
            .and_then(|c| c["workspace"].as_str().map(str::to_string))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(get_default_workspace);
        let mut ordered = Vec::with_capacity(child_snapshots.len());
        let mut remaining = child_snapshots;
        for p in child_order {
            if let Some(snap) = remaining.remove(&p) {
                ordered.push((p, snap));
            }
        }
        for (p, snap) in remaining {
            ordered.push((p, snap));
        }
        self.record_changed_paths_into_turn(&parent_turn, &parent_ws, ordered)
            .await;
    }

    async fn reconcile_bg_shell_ids(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        workspace: &str,
        bg_shell_states: &mut HashMap<String, PreShellFileState>,
        done_ids: Vec<String>,
    ) {
        for cmd_id in done_ids {
            if let Some(pre) = bg_shell_states.remove(&cmd_id) {
                let changed = tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                    .await
                    .unwrap_or_default();
                self.record_changed_paths_into_turn(turn, workspace, changed)
                    .await;
            }
        }
    }

    async fn handle_shell_tool_post_exec(
        &self,
        ctx: &TurnRunCtx<'_>,
        fn_name: &str,
        args_val: &Value,
        out: &str,
        pre_shell: Option<PreShellFileState>,
        bg: (
            &mut HashMap<String, String>,
            &mut HashMap<String, PreShellFileState>,
        ),
    ) {
        let (active_bg_cmds, bg_shell_states) = bg;
        if fn_name.eq_ignore_ascii_case("run_command") {
            if let Some(id_rest) =
                out.strip_prefix("Command still running in background (CommandId: ")
            {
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
                    if !bg_id.is_empty() {
                        if !is_explicit_daemon {
                            active_bg_cmds.insert(bg_id.clone(), cmd_str.to_string());
                        }
                        if let Some(pre) = pre_shell {
                            bg_shell_states.insert(bg_id, pre);
                        }
                    }
                    return;
                }
            }
            if let Some(pre) = pre_shell {
                let changed = tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                    .await
                    .unwrap_or_default();
                self.record_changed_paths_into_turn(ctx.turn, &ctx.workspace, changed)
                    .await;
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
                    if let Some(pre) = bg_shell_states.remove(cmd_id) {
                        let changed =
                            tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                                .await
                                .unwrap_or_default();
                        self.record_changed_paths_into_turn(ctx.turn, &ctx.workspace, changed)
                            .await;
                    }
                }
            }
        }
    }

    fn record_pre_write_snapshot_and_backup(
        &self,
        ctx: &TurnRunCtx<'_>,
        fn_name: &str,
        args_val: &Value,
    ) {
        if !is_file_modify_tool(fn_name) {
            return;
        }
        if let Some(target_path) = extract_file_path_from_args(args_val, &ctx.workspace) {
            let key = target_path.display().to_string();
            let mut g = lock_unpoison(ctx.turn);
            if !g.file_snapshots.contains_key(&key) {
                let snap = read_text_snapshot(&target_path, DIFF_SNAPSHOT_MAX_BYTES);
                g.file_snapshots.insert(key.clone(), snap);
                g.edited_file_order.push(key);
            }
        }
        let backup_set_dir = file_modify_op(fn_name, args_val).and_then(|op| {
            let target_path = extract_file_path_from_args(args_val, &ctx.workspace)?;
            let pre = read_text_snapshot(&target_path, 32 * 1024 * 1024);
            let turn_id = lock_unpoison(ctx.turn).turn_id.clone();
            let parent_cid = if ctx.subagent_run_id.is_empty() {
                None
            } else {
                self.db
                    .subagent_run_get(ctx.subagent_run_id)
                    .and_then(|r| r["parent_conversation_id"].as_str().map(str::to_string))
            };
            let set_dir = backups::record_backup(
                &self.db,
                ctx.cid,
                &turn_id,
                op,
                &target_path,
                pre.as_deref(),
                parent_cid.as_deref(),
            )?;
            let mut g = lock_unpoison(ctx.turn);
            let dir_s = set_dir.display().to_string();
            if !g.backup_sets.contains(&dir_s) {
                g.backup_sets.push(dir_s.clone());
            }
            Some(dir_s)
        });
        if backup_set_dir.is_some() {
            tracing::info!(cid = ctx.cid, tool = %fn_name, "file backup recorded before write");
        }
    }

    async fn execute_tool_call_item(
        self: &Arc<Self>,
        ctx: &TurnRunCtx<'_>,
        tc_id: &str,
        fn_name: &str,
        args_val: &Value,
        track: &mut ToolStepTrack<'_>,
    ) -> String {
        if fn_name.eq_ignore_ascii_case("ask_user") {
            if !ctx.subagent_run_id.is_empty() {
                let err = "Error: subagents cannot prompt the user directly; report the blocker to the parent agent.".to_string();
                *track.tool_err = err.clone();
                return err;
            }
            return self
                .request_user_question(ctx.cid, ctx.turn, tc_id, args_val, track.tool_err)
                .await;
        }

        if fn_name.eq_ignore_ascii_case("share_file") {
            if !ctx.subagent_run_id.is_empty() {
                let err = "Error: subagents cannot share files directly in chat; return the file path or content to the parent agent.".to_string();
                *track.tool_err = err.clone();
                return err;
            }
            let already_shared = lock_unpoison(ctx.turn).shared_files.len();
            let args_clone = args_val.clone();
            let ws_clone = ctx.workspace.clone();
            let allow_outside = ctx.allow_outside_reads;
            let db_dir_clone = self.db.db_dir().to_path_buf();
            let res = tokio::task::spawn_blocking(move || {
                execute_share_file(
                    &args_clone,
                    &ws_clone,
                    allow_outside,
                    Some(&db_dir_clone),
                    already_shared,
                )
            })
            .await
            .unwrap_or_else(|e| Err(format!("Error: share_file panicked: {e}")));
            return match res {
                Ok(file_meta) => {
                    let fname = file_meta["name"].as_str().unwrap_or("file").to_string();
                    let size = file_meta["size"].as_u64().unwrap_or(0);
                    let url = file_meta["url"].as_str().unwrap_or("").to_string();
                    {
                        let mut g = lock_unpoison(ctx.turn);
                        g.shared_files.push(file_meta);
                        let all = g.shared_files.clone();
                        g.emit("shared_files", json!({"files": all}));
                    }
                    format!(
                        "Shared `{fname}` ({size} bytes) directly in the chat window (download URL: {url}). The user now sees an interactive preview/download card for this file."
                    )
                }
                Err(err) => {
                    *track.tool_err = err.clone();
                    err
                }
            };
        }

        if fn_name.eq_ignore_ascii_case("update_steps") {
            *track.step_called_update_steps = true;
            *track.steps_since_plan_update = 0;
            let ops = parse_step_operations(args_val);
            let mut g = lock_unpoison(ctx.turn);
            let (merged, note) = apply_step_operations(&g.steps, &ops);
            let (merged, auto_started) = auto_start_next_pending_step(&merged);
            g.steps = merged.clone();
            g.emit("steps", json!({"steps": merged}));
            let _ = self.db.plan_steps_set(ctx.cid, &merged);
            let auto_note = auto_started
                .map(|(idx, t)| format!(" Auto-started step {idx} as in_progress: {t}."))
                .unwrap_or_default();
            let header = match note {
                Some(n) => format!(
                    "Steps updated and persisted ({} steps in plan). {n}{auto_note}",
                    merged.len()
                ),
                None => format!(
                    "Steps updated and persisted ({} steps in plan).{auto_note}",
                    merged.len()
                ),
            };
            return if merged.is_empty() {
                header
            } else {
                format!("{header}\n\n{}", format_plan_status(&merged))
            };
        }

        if fn_name.eq_ignore_ascii_case("get_steps") {
            let mem = lock_unpoison(ctx.turn).steps.clone();
            let db_rows = self.db.plan_steps_get(ctx.cid);
            let steps = if mem.is_empty() { db_rows } else { mem };
            return format_plan_status(&steps);
        }

        if fn_name.eq_ignore_ascii_case("invoke_subagent") {
            if !ctx.allow_subagents {
                let err = "Error: subagents are disabled.".to_string();
                *track.tool_err = err.clone();
                return err;
            }
            let (sub_prompt, sub_role, sub_model, sub_ws, sub_ro) =
                parse_subagent_call_args(args_val, &ctx.workspace);
            let started = now_ts();
            return match self.launch_subagent(
                ctx.cid,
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
                    {
                        let mut g = lock_unpoison(ctx.turn);
                        if track.tool_entry_idx < g.tools.len() {
                            g.tools[track.tool_entry_idx]["subagent_run_id"] = json!(rid);
                        }
                    }
                    let res = self
                        .wait_for_subagent_run(ctx.turn, &rid, track.tool_err)
                        .await;
                    let dur = (now_ts() - started).max(0.0);
                    let toks = self
                        .db
                        .subagent_run_get(&rid)
                        .and_then(|r| r["tokens"].as_u64())
                        .unwrap_or(0);
                    *track.sub_meta = Some((rid, toks, dur));
                    res
                }
                Err(e) => {
                    *track.tool_err = e.clone();
                    format!("Subagent error: {e}")
                }
            };
        }

        if ctx.orchestrator_only {
            let err = format!(
                "Error: orchestrator-only mode disables direct tool '{fn_name}'. Delegate this work via `invoke_subagent`."
            );
            *track.tool_err = err.clone();
            return err;
        }

        if let Some(mcp_spec) = ctx.mcp_map.get(fn_name) {
            let out = call_mcp_tool(&self.http, mcp_spec, args_val.clone()).await;
            if out.starts_with("Error:") {
                *track.tool_err = out.clone();
            }
            return out;
        }

        // v5.5.8 lazy tool loading: `mcp_search` returns matching deferred-tool
        // catalog entries. v5.6.0: execution of a deferred tool by name still
        // resolves via ctx.mcp_map above; schema advertising is handled by the
        // on-demand activation pass in `process_step_tool_calls`.
        if fn_name.eq_ignore_ascii_case(MCP_SEARCH_TOOL_NAME) {
            let query = args_val["query"].as_str().unwrap_or("");
            // Search AND activate: a match is only useful if the model can
            // call it on the very next request, so load the schemas of the top
            // matches now (they are advertised from the next step onward).
            let (matches, activated_now, already_active) = {
                let mut guard = lock_unpoison(&ctx.deferred_state);
                let ds = &mut *guard;
                let matches = search_deferred_tools(&ds.0, query);
                let names: Vec<String> = matches
                    .iter()
                    .take(MCP_SEARCH_ACTIVATE_LIMIT)
                    .filter_map(|m| m["name"].as_str().map(str::to_string))
                    .collect();
                let loaded = activate_deferred_tools(&mut ds.0, &mut ds.1, &ctx.mcp_all, &names);
                ds.2.extend(loaded);
                let q = query.trim().to_ascii_lowercase();
                let already: Vec<String> =
                    ds.1.iter()
                        .filter(|n| {
                            !q.is_empty()
                                && q.split_whitespace()
                                    .any(|tok| n.to_ascii_lowercase().contains(tok))
                        })
                        .cloned()
                        .collect();
                (matches, names, already)
            };
            if matches.is_empty() {
                if !already_active.is_empty() {
                    return format!(
                        "These matching MCP tools are ALREADY loaded and callable now by name: {}. Call them directly.",
                        already_active.join(", ")
                    );
                }
                return "Error: no deferred MCP tools matched that query. If no MCP tool fits, use built-in tools or run_command instead.".to_string();
            }
            let rendered: Vec<String> = matches
                .iter()
                .map(|m| {
                    format!(
                        "- {}: {}",
                        m["name"].as_str().unwrap_or(""),
                        m["description"].as_str().unwrap_or("")
                    )
                })
                .collect();
            return format!(
                "Deferred MCP tool matches:\n{}\n\nLoaded and now callable by exact name (full schema is attached to your tool list on the NEXT step): {}. Call the one you need in your next step — do not call mcp_search again for it.",
                rendered.join("\n"),
                activated_now.join(", ")
            );
        }

        let def_tid = lock_unpoison(&self.term_lru).get(ctx.cid).cloned();
        let ws_clone = ctx.workspace.clone();
        let pool = self.shell_pool.clone();
        let fn_clone = fn_name.to_string();
        let args_clone = args_val.clone();
        let db_dir_clone = self.db.db_dir().to_path_buf();
        let allow_outside = ctx.allow_outside_reads;
        let read_only = ctx.read_only;
        let is_run_cmd = fn_name.eq_ignore_ascii_case("run_command");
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
                Some(capture_pre_shell_state(cmd_str, &ws_clone, cwd_opt))
            } else {
                None
            };
            let (out, used_tid) = execute_sync_fs_tool(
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

        if let Some(tid) = used_tid {
            let mut tlru = lock_unpoison(&self.term_lru);
            if tlru.len() >= MAX_TERM_LRU && !tlru.contains_key(ctx.cid) {
                tlru.clear();
            }
            tlru.insert(ctx.cid.to_string(), tid);
        }
        self.handle_shell_tool_post_exec(
            ctx,
            fn_name,
            args_val,
            &out,
            pre_shell,
            (track.active_bg_cmds, track.bg_shell_states),
        )
        .await;
        if is_tool_error_output(&out) {
            *track.tool_err = out.clone();
        }
        out
    }

    async fn wait_for_subagent_run(
        &self,
        parent_turn: &Arc<Mutex<LiveTurn>>,
        rid: &str,
        tool_err: &mut String,
    ) -> String {
        loop {
            if lock_unpoison(parent_turn).cancelled {
                self.cancel_subagent(rid);
                *tool_err = "Cancelled".to_string();
                return "Subagent cancelled.".to_string();
            }
            if let Some(cur) = self.db.subagent_run_get(rid) {
                match cur["status"].as_str().unwrap_or("") {
                    "done" => return cur["result"].as_str().unwrap_or("").to_string(),
                    "error" | "cancelled" => {
                        *tool_err = cur["error"]
                            .as_str()
                            .unwrap_or("Subagent failed")
                            .to_string();
                        return tool_err.clone();
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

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
                        let out = call_mcp_tool(&http_c, &mcp_spec, args_c).await;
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
                                Some(capture_pre_shell_state(cmd_str, &ws_clone, cwd_opt))
                            } else {
                                None
                            };
                            let (out, used_tid) = execute_sync_fs_tool(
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
                let diff = compute_approval_diff_with_policy(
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
                    let repaired = deferred_dead_end_result(&unknown_name, &args_val, ctx);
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

            {
                let mut g = lock_unpoison(ctx.turn);
                g.running_tools = g.running_tools.saturating_sub(1);
                let mut entry = json!({
                    "id": tc_id,
                    "name": fn_name,
                    "args": args_val,
                    "status": if tool_err.is_empty() { "done" } else { "error" },
                    "result": tool_result,
                    "error": truncate_chars(&tool_err, 4_000),
                });
                if let Some((rid, toks, dur)) = sub_meta {
                    entry["subagent_run_id"] = json!(rid);
                    if toks > 0 {
                        entry["tokens"] = json!(toks);
                    }
                    entry["duration_s"] = json!(dur);
                }
                if tool_entry_idx < g.tools.len() {
                    g.tools[tool_entry_idx] = entry.clone();
                }
                g.emit("tool_result", entry);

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

        if !step_called_update_steps {
            let current_steps = lock_unpoison(ctx.turn).steps.clone();
            let has_open = current_steps
                .iter()
                .any(|s| matches!(s["status"].as_str(), Some("in_progress" | "pending")));
            if has_open {
                *steps_since_plan_update += 1;
                if let Some(reminder) =
                    format_plan_sync_reminder(&current_steps, *steps_since_plan_update)
                {
                    if let Some(last_msg) = messages.last_mut() {
                        if last_msg["role"].as_str() == Some("tool") {
                            let existing = last_msg["content"].as_str().unwrap_or("");
                            last_msg["content"] = json!(format!("{existing}\n\n{reminder}"));
                            *steps_since_plan_update = 0;
                        }
                    }
                }
            }
        }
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
        let mcp_tools = discover_enabled_mcp_tools(&self.http, &self.db, &selected_mcp_ids).await;
        let mcp_map: HashMap<String, McpToolSpec> = mcp_tools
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
        let deferred_threshold = cfg["agent"]["mcp_defer_threshold"]
            .as_i64()
            .filter(|t| *t >= 4)
            .unwrap_or(10) as usize;
        let mut deferred_catalog: Vec<DeferredToolEntry> = if mcp_tools.len() > deferred_threshold
            && cfg["agent"]["mcp_defer_enabled"].as_bool().unwrap_or(true)
        {
            let all_names: Vec<String> = mcp_tools.iter().map(|t| t.exposed_name.clone()).collect();
            let (_eager, deferred) = partition_mcp_tools(&mcp_tools, &all_names);
            deferred
        } else {
            Vec::new()
        };
        let deferred_state: Arc<Mutex<DeferredTurnState>> = Arc::new(Mutex::new((
            std::mem::take(&mut deferred_catalog),
            Vec::new(),
            Vec::new(),
        )));
        let tool_schemas = if !lock_unpoison(&deferred_state).0.is_empty() {
            // Build schemas with the eager MCP tools only, then append the
            // `mcp_search` gateway tool whose result carries the deferred catalog.
            let eager_mcp: Vec<crate::mcp::McpToolSpec> = mcp_tools
                .iter()
                .filter(|t| {
                    !lock_unpoison(&deferred_state)
                        .0
                        .iter()
                        .any(|d| d.exposed_name == t.exposed_name)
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
        let mut leaked_retries = 0u8;
        let mut length_retries = 0u8;
        let mut ctx_recoveries = 0u8;
        let mut auto_compactions = 0u8;
        let mut bg_wait_retries = 0u8;
        let mut holistic_retries = 0u8;
        let mut dangling_retries = 0u8;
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
                && auto_compactions < 6
            {
                auto_compactions += 1;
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
                    let low_e = e.to_ascii_lowercase();
                    let is_ctx_err = low_e.contains("context")
                        || low_e.contains("too long")
                        || low_e.contains("exceed")
                        || low_e.contains("n_ctx")
                        || low_e.contains("maximum");
                    if is_ctx_err && ctx_recoveries < 4 {
                        ctx_recoveries += 1;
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
                    if leaked_retries < 3 {
                        leaked_retries += 1;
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
                    && length_retries < 2
                {
                    length_retries += 1;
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
                if !active_bg_cmds.is_empty() && bg_wait_retries < 16 {
                    bg_wait_retries += 1;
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

                if holistic_retries < 4 {
                    let incomplete_titles: Vec<String> = lock_unpoison(turn)
                        .steps
                        .iter()
                        .filter(|s| matches!(s["status"].as_str(), Some("in_progress" | "pending")))
                        .filter_map(|s| s["title"].as_str().map(str::to_string))
                        .collect();
                    if !incomplete_titles.is_empty() {
                        holistic_retries += 1;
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
                let trimmed_text = step.text.trim_end();
                if dangling_retries < 2
                    && step_iter > 1
                    && trimmed_text.ends_with(':')
                    && !trimmed_text.ends_with("```")
                {
                    dangling_retries += 1;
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
            self.send_turn_push(cid, &final_content, &upstream, &messages, &tool_schemas)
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
        let ap = PendingApproval::new_with_sender(
            aid.clone(),
            cid.to_string(),
            tool_name.to_string(),
            args.clone(),
            diff.to_string(),
            now_ts(),
            tx,
        );
        let pub_json = ap.to_public_json();
        lock_unpoison(&self.approvals).insert(aid.clone(), ap);
        lock_unpoison(turn).emit("approval_required", pub_json);

        let db_c = self.db.clone();
        let client_c = self.http.clone();
        let title = format!("Approval needed: {tool_name}");
        let body = format!("Tap to review pending {tool_name} action");
        let url = format!("/?cid={cid}");
        let tag = format!("approval-{aid}");
        tokio::spawn(async move {
            let _ = send_push(&db_c, &client_c, &title, &body, &url, &tag, "").await;
        });

        let cancel_notify = lock_unpoison(turn).cancel_notify.clone();
        enum ApprovalWaitOutcome {
            Cancelled,
            TimedOut,
            Resolved(bool),
        }
        let outcome = tokio::select! {
            _ = cancel_notify.notified() => ApprovalWaitOutcome::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(300)) => ApprovalWaitOutcome::TimedOut,
            r = rx => ApprovalWaitOutcome::Resolved(r.unwrap_or(false)),
        };
        let was_pending = lock_unpoison(&self.approvals).remove(&aid).is_some();
        match outcome {
            ApprovalWaitOutcome::Resolved(b) => b,
            ApprovalWaitOutcome::TimedOut => {
                if was_pending {
                    lock_unpoison(turn).emit(
                        "approval_resolved",
                        json!({"approval_id": aid, "approved": false, "timeout": true}),
                    );
                }
                false
            }
            ApprovalWaitOutcome::Cancelled => {
                if was_pending {
                    lock_unpoison(turn).emit(
                        "approval_resolved",
                        json!({"approval_id": aid, "approved": false, "cancelled": true}),
                    );
                }
                false
            }
        }
    }

    async fn request_user_question(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        tool_call_id: &str,
        args: &Value,
        tool_err: &mut String,
    ) -> String {
        let (title, questions) = match parse_ask_user_args(args) {
            Ok(parsed) => parsed,
            Err(err) => {
                *tool_err = err.clone();
                return err;
            }
        };
        let qid = Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let pq = PendingQuestion::new_with_sender(
            qid.clone(),
            cid.to_string(),
            tool_call_id.to_string(),
            title.clone(),
            questions.clone(),
            now_ts(),
            tx,
        );
        let pub_json = pq.to_public_json();
        lock_unpoison(&self.pending_questions).insert(qid.clone(), pq);
        lock_unpoison(turn).emit("question_required", pub_json);

        let first_q = questions
            .first()
            .and_then(|q| q["question"].as_str())
            .unwrap_or("Input requested");
        let db_c = self.db.clone();
        let client_c = self.http.clone();
        let push_title = if title.is_empty() {
            "Question from Antigravity".to_string()
        } else {
            format!("Question: {title}")
        };
        let push_body = truncate_chars(first_q, 120);
        let url = format!("/?cid={cid}");
        let tag = format!("question-{qid}");
        tokio::spawn(async move {
            let _ = send_push(&db_c, &client_c, &push_title, &push_body, &url, &tag, "").await;
        });

        let cancel_notify = lock_unpoison(turn).cancel_notify.clone();
        enum WaitOutcome {
            Cancelled,
            TimedOut,
            Resolved(Option<Value>),
        }
        let outcome = tokio::select! {
            _ = cancel_notify.notified() => WaitOutcome::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(600)) => WaitOutcome::TimedOut,
            r = rx => WaitOutcome::Resolved(r.unwrap_or(None)),
        };
        let was_still_pending = lock_unpoison(&self.pending_questions)
            .remove(&qid)
            .is_some();

        match outcome {
            WaitOutcome::Cancelled => {
                if was_still_pending {
                    lock_unpoison(turn).emit(
                        "question_resolved",
                        json!({"question_id": qid, "answered": false, "skipped": true}),
                    );
                }
                *tool_err = "Cancelled by user.".to_string();
                "Cancelled by user.".to_string()
            }
            WaitOutcome::TimedOut => {
                if was_still_pending {
                    lock_unpoison(turn).emit(
                        "question_resolved",
                        json!({"question_id": qid, "answered": false, "skipped": false, "timeout": true}),
                    );
                }
                json!({
                    "status": "timed_out",
                    "note": "User did not respond within 10 minutes."
                })
                .to_string()
            }
            WaitOutcome::Resolved(Some(submission)) => {
                format_ask_user_answer_result(&questions, &submission)
            }
            WaitOutcome::Resolved(None) => json!({
                "status": "skipped",
                "note": "User dismissed the prompt without answering. Proceed with reasonable defaults or ask again only if strictly blocked."
            })
            .to_string(),
        }
    }
}
