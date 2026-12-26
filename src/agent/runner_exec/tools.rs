//! Turn execution: `execute_single_turn` (multi-step LLM loop) and `process_step_tool_calls`. Split from `runner_exec.rs` (v5.20.0); queue/cancel state lives in `runner_state.rs`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::tools::{
    is_file_modify_tool, needs_approval, truncate_chars, PreShellFileState, TurnShellScope,
};
use crate::util::{lock_unpoison, now_ts};

use super::super::live_turn::wait_turn_cancel;
use super::super::llm::StepOutcome;
use super::super::runner_common::{
    check_pre_tool_policy, is_parallel_read_fs_tool, is_plan_bookkeeping_tool,
    is_tool_error_output, parse_subagent_call_args, parse_subagent_max_steps,
    validate_tool_call_args, ToolStepTrack, TurnRunCtx,
};
use super::super::runner_recovery::ToolLoopBreaker;
use super::super::AgentManager;

use uuid::Uuid;

impl AgentManager {
    /// Execute every tool call of one streamed step: pre-launch the parallel-
    /// safe prefix (read-only FS tools, auto-approved MCP calls, read-only
    /// subagents), then walk the calls in order — approval-gating mutating
    /// calls, and recording each result into the live turn and the request
    /// transcript.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn process_step_tool_calls(
        self: &Arc<Self>,
        ctx: &TurnRunCtx<'_>,
        step: &StepOutcome,
        messages: &mut Vec<Value>,
        active_bg_cmds: &mut HashMap<String, String>,
        bg_shell_states: &mut HashMap<String, PreShellFileState>,
        steps_since_plan_update: &mut u32,
        tool_breaker: &mut ToolLoopBreaker,
    ) -> bool {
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
                max_steps: Option<u32>,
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
                    let sub_max_steps = parse_subagent_max_steps(&args_val);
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
                        max_steps: sub_max_steps,
                    });
                } else if is_plan_bookkeeping_tool(&low)
                    || (!ctx.orchestrator_only
                        && (is_parallel_read_fs_tool(&low)
                            || (ctx
                                .mcp_map
                                .get(fn_name)
                                .is_some_and(|m| !ctx.read_only || m.read_only)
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
                    if let Ok(run) = self.launch_subagent_with_max_steps(
                        ctx.cid,
                        &sc.prompt,
                        &sc.role,
                        &batch_id,
                        &sc.role,
                        &sc.model,
                        &sc.ws,
                        sc.read_only,
                        sc.max_steps,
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
                let is_mcp = ctx
                    .mcp_map
                    .get(&fn_name)
                    .is_some_and(|m| !ctx.read_only || m.read_only)
                    && !needs_approval(&ctx.approval_mode, &fn_name);
                // Strictly read-only FS/status tools only: never pre-launch
                // `run_command` in parallel (even in yolo mode) because shell
                // commands can mutate files, depend on prior commands, or race
                // pre/post git diff snapshots.
                let is_parallel_fs = is_parallel_read_fs_tool(&low);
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
                if tool_breaker.check_blocked(&fn_name, &args_val).is_some()
                    || check_pre_tool_policy(&fn_name, &args_val, &ctx.blocked_shell_patterns)
                        .is_some()
                    || validate_tool_call_args(&fn_name, &args_val).is_some()
                {
                    break;
                }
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
                    let cid_clone = ctx.cid.to_string();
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
                        let _tool_permit = super::super::runner_common::tool_blocking_semaphore()
                            .acquire()
                            .await
                            .ok();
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
                                crate::tools::execute_sync_fs_tool_with_turn_scope_and_cid(
                                    &fn_clone,
                                    &args_clone,
                                    &ws_clone,
                                    allow_outside,
                                    read_only,
                                    &pool,
                                    def_tid.as_deref(),
                                    Some(&db_dir_clone),
                                    turn_scope.as_mut(),
                                    Some(cid_clone.as_str()),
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
                drop(g);
                // Keep transcript valid for warm continuation: every remaining tool_call
                // must have a matching `role: "tool"` response.
                for rem_tc in &step.tool_calls[tc_pos..] {
                    let rem_id = rem_tc["id"].as_str().unwrap_or("call_1");
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": rem_id,
                        "content": reason,
                    }));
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
                Ok(v) => {
                    let guard_err = tool_breaker
                        .check_blocked(&fn_name, &v)
                        .or_else(|| check_pre_tool_policy(&fn_name, &v, &ctx.blocked_shell_patterns))
                        .or_else(|| validate_tool_call_args(&fn_name, &v));
                    (v, guard_err)
                }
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
            let mut is_framework_origin = false;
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
                        is_framework_origin = true;
                        let msg = if lock_unpoison(ctx.turn).cancelled {
                            "Cancelled by user."
                        } else {
                            "Interrupted for queued message."
                        };
                        (msg.to_string(), msg.to_string(), None, None)
                    }
                    res = &mut handle => res.unwrap_or_else(|e| {
                        is_framework_origin = true;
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
                is_framework_origin = true;
                tool_err = perr.clone();
                perr
            } else if !approved {
                is_framework_origin = true;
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
                let res = self
                    .execute_tool_call_item(ctx, &tc_id, &fn_name, &args_val, &mut track)
                    .await;
                if ctx.orchestrator_only
                    || res.starts_with("Policy block:")
                    || res.starts_with("Circuit breaker:")
                    || res.starts_with("Tool panicked:")
                    || res.starts_with("Error: subagents ")
                    || res.starts_with("Error: orchestrator-only ")
                {
                    is_framework_origin = true;
                }
                res
            };

            if is_file_modify_tool(&fn_name) && tool_err.is_empty() {
                self.refresh_turn_file_changes(ctx.turn, &ctx.workspace)
                    .await;
            }

            let breaker_warn =
                tool_breaker.record_outcome(&fn_name, &args_val, !tool_err.is_empty(), &tool_err);

            self.finalize_tool_call_entry(
                ctx,
                &tc_id,
                &fn_name,
                &args_val,
                tool_entry_idx,
                tool_result,
                tool_err,
                is_framework_origin,
                breaker_warn.as_deref(),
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
        )
    }
}
