//! Interactive human-in-the-loop prompts for the turn loop: approval gating
//! for file-mutating / non-allowlisted tools, `ask_user` question cards, and
//! the live-turn diff/file-change bookkeeping that feeds the UI.
//! Extracted from runner.rs (v5.6.2 module split) — behavior identical.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::backups;
use crate::push::send_push;
use crate::tools::{
    apply_step_operations, auto_start_next_pending_step, build_file_diff_entry,
    file_modify_op, format_ask_user_answer_result, format_plan_status,
    format_plan_sync_reminder, is_file_modify_tool, parse_ask_user_args, parse_step_operations,
    read_text_snapshot, truncate_chars, DIFF_SNAPSHOT_MAX_BYTES,
};
use crate::util::{lock_unpoison, now_ts};

use super::live_turn::{
    truncate_tool_result_preview, wait_turn_cancel, LiveTurn, PendingApproval, PendingQuestion,
};
use super::runner_common::{
    is_tool_error_output, parse_subagent_call_args, ToolStepTrack, TurnRunCtx, MAX_TERM_LRU,
};
use super::AgentManager;

/// Approval prompts time out to DENY after this long (deny-by-default; see
/// docs/THREAT_MODEL.md). Questions get a longer grace window.
pub(super) const APPROVAL_TIMEOUT_SECS: u64 = 300;
pub(super) const QUESTION_TIMEOUT_SECS: u64 = 600;

/// RAII guard keeping the `active_turns` counter honest even on panic/unwind.
pub(super) struct ActiveTurnGuard<'a>(pub &'a Mutex<usize>);

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        let mut cnt = lock_unpoison(self.0);
        *cnt = cnt.saturating_sub(1);
    }
}

impl AgentManager {
    /// Record a tool result into the live turn (SSE `tool_result` event, the
    /// persisted tools array, and the streaming DB snapshot) and push the
    /// matching `tool` message onto the request transcript.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finalize_tool_call_entry(
        &self,
        ctx: &TurnRunCtx<'_>,
        tc_id: &str,
        fn_name: &str,
        args_val: &Value,
        tool_entry_idx: usize,
        tool_result: String,
        tool_err: String,
        sub_meta: Option<(String, u64, f64)>,
        messages: &mut Vec<Value>,
    ) {
        let result_preview = truncate_tool_result_preview(&tool_result);
        {
            let mut g = lock_unpoison(ctx.turn);
            g.running_tools = g.running_tools.saturating_sub(1);
            let mut entry = json!({
                "id": tc_id,
                "name": fn_name,
                "args": args_val,
                "status": if tool_err.is_empty() { "done" } else { "error" },
                "result": result_preview,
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

    /// After a step that did not call `update_steps`: if the plan card still
    /// has open steps, append an escalating sync reminder to the last tool
    /// result so the model keeps the card current.
    pub(super) fn maybe_append_plan_sync_reminder(
        &self,
        ctx: &TurnRunCtx<'_>,
        step_called_update_steps: bool,
        steps_since_plan_update: &mut u32,
        messages: &mut [Value],
    ) {
        if step_called_update_steps {
            return;
        }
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

    /// Capture the pre-write snapshot of a file-modifying tool's target and
    /// record a backup set BEFORE the write executes (undo baseline).
    pub(super) fn record_pre_write_snapshot_and_backup(
        &self,
        ctx: &TurnRunCtx<'_>,
        fn_name: &str,
        args_val: &Value,
    ) {
        if ctx.read_only || ctx.orchestrator_only || !is_file_modify_tool(fn_name) {
            return;
        }
        let Some(raw) = crate::tools::extract_raw_path(args_val) else {
            return;
        };
        let Ok(target_path) = crate::tools::resolve_workspace_path(
            raw,
            &ctx.workspace,
            ctx.allow_outside_reads,
            true,
            Some(self.db.db_dir()),
        ) else {
            return;
        };
        {
            let key = target_path.display().to_string();
            let already = lock_unpoison(ctx.turn).file_snapshots.contains_key(&key);
            if !already {
                let snap = read_text_snapshot(&target_path, DIFF_SNAPSHOT_MAX_BYTES);
                let mut g = lock_unpoison(ctx.turn);
                if !g.file_snapshots.contains_key(&key) {
                    g.file_snapshots.insert(key.clone(), snap);
                    g.edited_file_order.push(key);
                }
            }
        }
        let backup_set_dir = file_modify_op(fn_name, args_val).and_then(|op| {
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

    /// Execute one tool call: interactive prompts (ask_user/share_file), plan
    /// bookkeeping, subagent delegation, MCP dispatch, then the built-in
    /// filesystem/shell tools.
    pub(super) async fn execute_tool_call_item(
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

        if fn_name.eq_ignore_ascii_case("update_steps") {
            *track.step_called_update_steps = true;
            *track.steps_since_plan_update = 0;
            let ops = parse_step_operations(args_val);
            let (merged, note, auto_started) = {
                let mut g = lock_unpoison(ctx.turn);
                let (merged, note) = apply_step_operations(&g.steps, &ops);
                let (merged, auto_started) = auto_start_next_pending_step(&merged);
                g.steps = merged.clone();
                g.emit("steps", json!({"steps": merged}));
                (merged, note, auto_started)
            };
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
                crate::tools::execute_share_file(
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
                    if let Some(sn) = file_meta["stored_name"].as_str() {
                        let owner = self
                            .db
                            .get_conversation(ctx.cid)
                            .and_then(|c| c["owner_username"].as_str().map(str::to_string))
                            .unwrap_or_default();
                        let _ = self.db.set_file_owner("shared", sn, &owner, ctx.cid);
                    }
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

        // Every enabled MCP tool's full schema is advertised on every request
        // (v5.8.0: lazy/deferred loading removed), so a dispatchable MCP call
        // always resolves here by its exposed name.
        if !ctx.read_only {
            if let Some(mcp_spec) = ctx.mcp_map.get(fn_name) {
                let out = tokio::select! {
                    _ = wait_turn_cancel(ctx.turn) => {
                        *track.tool_err = "Cancelled.".to_string();
                        return "Cancelled.".to_string();
                    }
                    res = crate::mcp::call_mcp_tool(&self.http, mcp_spec, args_val.clone()) => res,
                };
                if is_tool_error_output(&out) {
                    *track.tool_err = out.clone();
                }
                return out;
            }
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
        let turn_id = lock_unpoison(ctx.turn).turn_id.clone();
        let is_shell_tool = matches!(
            fn_name.to_ascii_lowercase().as_str(),
            "run_command" | "command_status" | "send_command_input"
        );
        let turn_scope = if is_shell_tool {
            Some(crate::tools::TurnShellScope::new(&pool, &turn_id).with_owner_scope(ctx.cid))
        } else {
            None
        };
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
            let (out, used_tid) = crate::tools::execute_sync_fs_tool_with_turn_scope(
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

    /// Poll a delegated subagent run until it settles; cancel-aware.
    pub(super) async fn wait_for_subagent_run(
        &self,
        parent_turn: &Arc<Mutex<LiveTurn>>,
        rid: &str,
        tool_err: &mut String,
    ) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
        loop {
            {
                let g = lock_unpoison(parent_turn);
                if g.cancelled {
                    drop(g);
                    self.cancel_subagent(rid);
                    *tool_err = "Cancelled".to_string();
                    return "Subagent cancelled.".to_string();
                }
                if g.interrupted_for_queue {
                    drop(g);
                    self.cancel_subagent(rid);
                    *tool_err = "Interrupted by queued message".to_string();
                    return "Interrupted by queued message while waiting for subagent.".to_string();
                }
            }
            if tokio::time::Instant::now() >= deadline {
                self.cancel_subagent(rid);
                *tool_err = "Subagent wait timed out after 3600s".to_string();
                return tool_err.clone();
            }
            match self.db.subagent_run_get(rid) {
                Some(cur) => match cur["status"].as_str().unwrap_or("") {
                    "done" => return cur["result"].as_str().unwrap_or("").to_string(),
                    "error" | "cancelled" => {
                        *tool_err = cur["error"]
                            .as_str()
                            .unwrap_or("Subagent failed")
                            .to_string();
                        return tool_err.clone();
                    }
                    _ => {}
                },
                None => {
                    *tool_err = "Subagent run record disappeared".to_string();
                    return tool_err.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Surface an approval prompt (SSE + push) and wait for the user's
    /// Allow/Deny. Times out to DENY after 300s; cancellation also denies.
    pub(super) async fn request_approval(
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
        {
            let mut g = lock_unpoison(turn);
            if g.cancelled || g.interrupted_for_queue {
                return false;
            }
            lock_unpoison(&self.approvals).insert(aid.clone(), ap);
            g.emit("approval_required", pub_json);
        }

        let db_c = self.db.clone();
        let client_c = self.http.clone();
        let title = format!("Approval needed: {tool_name}");
        let body = format!("Tap to review pending {tool_name} action");
        let url = format!("/?cid={cid}");
        let tag = format!("approval-{aid}");
        tokio::spawn(async move {
            let _ = send_push(&db_c, &client_c, &title, &body, &url, &tag, "").await;
        });

        enum ApprovalWaitOutcome {
            Cancelled,
            TimedOut,
            Resolved(bool),
        }
        let outcome = tokio::select! {
            _ = wait_turn_cancel(turn) => ApprovalWaitOutcome::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(APPROVAL_TIMEOUT_SECS)) => ApprovalWaitOutcome::TimedOut,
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

    /// Render an `ask_user` question card (SSE + push) and wait up to 600s
    /// for the user's submission; returns the formatted answer for the model.
    pub(super) async fn request_user_question(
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
        {
            let mut g = lock_unpoison(turn);
            if g.cancelled || g.interrupted_for_queue {
                *tool_err = "Cancelled by user.".to_string();
                return "Cancelled by user.".to_string();
            }
            lock_unpoison(&self.pending_questions).insert(qid.clone(), pq);
            g.emit("question_required", pub_json);
        }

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

        enum WaitOutcome {
            Cancelled,
            TimedOut,
            Resolved(Option<Value>),
        }
        let outcome = tokio::select! {
            _ = wait_turn_cancel(turn) => WaitOutcome::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(QUESTION_TIMEOUT_SECS)) => WaitOutcome::TimedOut,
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

    /// Record changed file paths (pre-write snapshots) into the live turn so
    /// the UI file-changes card can compute diffs.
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

    /// Recompute the live turn's file-change diff set from recorded snapshots.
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

    /// Merge a finished subagent's file snapshots into the parent turn's
    /// diff set (ordered by the child's edit order).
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
            .unwrap_or_else(crate::config::get_default_workspace);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_and_question_timeouts_match_threat_model() {
        // Deny-by-default approval window; questions get the longer grace.
        assert_eq!(APPROVAL_TIMEOUT_SECS, 300);
        assert_eq!(QUESTION_TIMEOUT_SECS, 600);
        const _: () = assert!(QUESTION_TIMEOUT_SECS > APPROVAL_TIMEOUT_SECS);
    }

    #[test]
    fn active_turn_guard_decrements_on_drop() {
        let counter = Mutex::new(3usize);
        {
            let _g = ActiveTurnGuard(&counter);
            assert_eq!(*lock_unpoison(&counter), 3);
        }
        assert_eq!(*lock_unpoison(&counter), 2);
    }

    #[test]
    fn active_turn_guard_never_underflows() {
        let counter = Mutex::new(0usize);
        {
            let _g = ActiveTurnGuard(&counter);
        }
        assert_eq!(*lock_unpoison(&counter), 0);
    }
}
