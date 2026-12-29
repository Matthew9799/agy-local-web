//! Tool-call execution: finalize entries, plan-sync reminder, pre-write snapshot/backup, execute_tool_call_item. Split 1:1 from `runner_approvals.rs` (v5.22.0).

use std::sync::Arc;

use serde_json::{json, Value};

use crate::backups;

use crate::tools::{
    apply_step_operations, auto_start_next_pending_step, file_modify_op, format_plan_status,
    format_plan_sync_reminder, is_file_modify_tool, parse_step_operations, read_text_snapshot,
    truncate_chars, DIFF_SNAPSHOT_MAX_BYTES,
};

use crate::util::{lock_unpoison, now_ts};

use super::super::live_turn::{truncate_tool_result_preview, wait_turn_cancel};

use super::super::runner_common::{
    is_tool_error_output, parse_subagent_call_args, parse_subagent_max_steps, ToolStepTrack,
    TurnRunCtx, MAX_TERM_LRU,
};
use super::super::AgentManager;

fn file_mtime_len_stamp(path: &std::path::Path) -> Option<(u64, u64)> {
    let md = std::fs::symlink_metadata(path).ok()?;
    if !md.is_file() {
        return None;
    }
    let mtime_ms = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some((mtime_ms, md.len()))
}

fn spill_oversized_tool_output(
    db_dir: &std::path::Path,
    cid: &str,
    turn_id: &str,
    tc_id: &str,
    raw: &str,
) -> Option<std::path::PathBuf> {
    const MAX_SPILL_BYTES: usize = 2 * 1024 * 1024;
    let cid_dir = crate::tools::spill_subdir_name(cid);
    let spill_dir = db_dir.join("tool_spill").join(cid_dir);
    std::fs::create_dir_all(&spill_dir).ok()?;
    let safe_tc: String = tc_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    let safe_tid: String = turn_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(24)
        .collect();
    let fname = format!(
        "{}_{}_{}.txt",
        if safe_tid.is_empty() {
            "turn"
        } else {
            &safe_tid
        },
        if safe_tc.is_empty() { "call" } else { &safe_tc },
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let path = spill_dir.join(fname);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&path).ok()?;
    let cut = super::super::sanitize::floor_char_boundary(raw, MAX_SPILL_BYTES);
    std::io::Write::write_all(&mut f, &raw.as_bytes()[..cut]).ok()?;
    Some(path)
}

impl AgentManager {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn finalize_tool_call_entry(
        &self,
        ctx: &TurnRunCtx<'_>,
        tc_id: &str,
        fn_name: &str,
        args_val: &Value,
        tool_entry_idx: usize,
        tool_result: String,
        tool_err: String,
        is_framework_origin: bool,
        breaker_warn: Option<&str>,
        sub_meta: Option<(String, u64, f64)>,
        messages: &mut Vec<Value>,
    ) {
        let result_preview = truncate_tool_result_preview(&tool_result);
        let ui_tc_id = {
            let mut g = lock_unpoison(ctx.turn);
            g.running_tools = g.running_tools.saturating_sub(1);
            let ui_tc_id = g
                .tools
                .get(tool_entry_idx)
                .and_then(|t| t.get("id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| tc_id.to_string());
            let mut entry = json!({
                "id": ui_tc_id,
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
            ui_tc_id
        };

        // Maintain per-turn read-file stamps for stale-edit detection.
        {
            let low_name = fn_name.to_ascii_lowercase();
            let track_stamp = tool_err.is_empty()
                && matches!(
                    low_name.as_str(),
                    "read_file"
                        | "view_file"
                        | "edit_file"
                        | "replace_file_content"
                        | "patch_file"
                        | "create_file"
                        | "write_to_file"
                );
            if track_stamp {
                if let Some(raw_p) = crate::tools::extract_raw_path(args_val) {
                    let for_write = !matches!(low_name.as_str(), "read_file" | "view_file");
                    if let Ok(resolved) = crate::tools::resolve_workspace_path(
                        raw_p,
                        &ctx.workspace,
                        ctx.allow_outside_reads,
                        for_write,
                        Some(self.db.db_dir()),
                    ) {
                        if let Some(stamp) = file_mtime_len_stamp(&resolved) {
                            let key = resolved.display().to_string();
                            lock_unpoison(ctx.turn).read_file_stamps.insert(key, stamp);
                        }
                    }
                }
            }
        }

        let llm_content = {
            let low = fn_name.to_ascii_lowercase();
            let is_internal_control = matches!(
                low.as_str(),
                "update_steps" | "get_steps" | "ask_user" | "share_file"
            );
            let is_paginated_reader = matches!(low.as_str(), "read_file" | "view_file");
            let total_chars = tool_result.chars().count();
            let body = if !is_internal_control
                && !is_paginated_reader
                && ctx.max_llm_tool_output_chars > 0
                && total_chars > ctx.max_llm_tool_output_chars
            {
                let turn_id = lock_unpoison(ctx.turn).turn_id.clone();
                let spill_note = spill_oversized_tool_output(
                    self.db.db_dir(),
                    ctx.cid,
                    &turn_id,
                    &ui_tc_id,
                    &tool_result,
                )
                .map(|p| {
                    format!(
                        "\n[Full raw output ({total_chars} chars) saved to {}; use `read_file` or `search_directory` to inspect omitted sections.]",
                        p.display()
                    )
                })
                .unwrap_or_default();
                format!(
                    "{}{spill_note}",
                    crate::agent::cap_llm_tool_output(&tool_result, ctx.max_llm_tool_output_chars)
                )
            } else {
                tool_result
            };
            let spot_source = if let Some(spec) = ctx.mcp_map.get(fn_name) {
                let srv = spec.server["name"].as_str().unwrap_or("mcp");
                format!("mcp.{srv}.{fn_name}")
            } else {
                fn_name.to_string()
            };
            // `P0-2`/`[SCAR-26]`: never skip spotlighting based on untrusted output prefixes!
            // Only explicit harness-generated messages (`is_framework_origin`) or internal control
            // tools bypass spotlighting.
            let mut framed = if !is_internal_control && !is_framework_origin {
                crate::agent::wrap_untrusted_output_with_nonce(
                    &spot_source,
                    &body,
                    ctx.untrusted_nonce.as_deref(),
                )
            } else {
                body
            };
            // `C7`: append authoritative circuit-breaker warning OUTSIDE `<untrusted_tool_output>`
            // inside `<agy_harness_notice>` so the model never treats it as untrusted data.
            if let Some(warn) = breaker_warn.filter(|w| !w.trim().is_empty()) {
                if !framed.starts_with("Circuit breaker:") {
                    framed = format!("{framed}\n\n{}", crate::agent::format_harness_notice(warn));
                }
            }
            framed
        };
        messages.push(json!({
            "role": "tool",
            "tool_call_id": tc_id,
            "content": llm_content,
        }));
    }

    /// After a step that did not call `update_steps`: if the plan card still
    /// has open steps, append an escalating sync reminder to the last tool
    /// result wrapped in `<agy_harness_notice>`. Returns `true` when emitted
    /// so `LocalQuantized` suppresses duplicate `[Progress check]` (`C6`).
    pub(in crate::agent) fn maybe_append_plan_sync_reminder(
        &self,
        ctx: &TurnRunCtx<'_>,
        step_called_update_steps: bool,
        steps_since_plan_update: &mut u32,
        messages: &mut [Value],
    ) -> bool {
        if step_called_update_steps {
            return false;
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
                        last_msg["content"] = json!(format!(
                            "{existing}\n\n{}",
                            crate::agent::format_harness_notice(&reminder)
                        ));
                        *steps_since_plan_update = 0;
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Capture the pre-write snapshot of a file-modifying tool's target and
    /// record a backup set BEFORE the write executes (undo baseline).
    pub(in crate::agent) fn record_pre_write_snapshot_and_backup(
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
    pub(in crate::agent) async fn execute_tool_call_item(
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
            let sub_max_steps = parse_subagent_max_steps(args_val);
            let started = now_ts();
            return match self.launch_subagent_with_max_steps(
                ctx.cid,
                &sub_prompt,
                &sub_role,
                "",
                &sub_role,
                &sub_model,
                &sub_ws,
                sub_ro,
                sub_max_steps,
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

        // Stale-read guard for `edit_file`: if this turn previously read the
        // target file and its on-disk `(mtime_ms, len)` changed externally since
        // that read, reject the edit so the model re-reads fresh content first.
        if !ctx.read_only
            && matches!(
                fn_name.to_ascii_lowercase().as_str(),
                "edit_file" | "replace_file_content" | "patch_file"
            )
        {
            if let Some(raw_p) = crate::tools::extract_raw_path(args_val) {
                if let Ok(resolved) = crate::tools::resolve_workspace_path(
                    raw_p,
                    &ctx.workspace,
                    ctx.allow_outside_reads,
                    true,
                    Some(self.db.db_dir()),
                ) {
                    let key = resolved.display().to_string();
                    let recorded = lock_unpoison(ctx.turn).read_file_stamps.get(&key).copied();
                    if let (Some(prev), Some(cur)) = (recorded, file_mtime_len_stamp(&resolved)) {
                        if prev != cur {
                            let err = format!(
                                "Error: {} was modified on disk since you last read it in this turn. Call `read_file` to inspect the current contents before editing.",
                                resolved.display()
                            );
                            *track.tool_err = err.clone();
                            return err;
                        }
                    }
                }
            }
        }

        // Every enabled MCP tool's full schema is advertised on every request
        // (v5.8.0: lazy/deferred loading removed), so a dispatchable MCP call
        // always resolves here by its exposed name. In read-only mode, only
        // MCP tools marked `read_only` are dispatchable.
        if let Some(mcp_spec) = ctx.mcp_map.get(fn_name) {
            if !ctx.read_only || mcp_spec.read_only {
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
        let cid_clone = ctx.cid.to_string();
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
            let (out, used_tid) = crate::tools::execute_sync_fs_tool_with_turn_scope_and_cid(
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
}
