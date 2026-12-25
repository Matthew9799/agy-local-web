//! Main turn driver: `execute_single_turn` — the multi-step LLM loop.
//! Setup, request assembly, step handling, KV diagnostics, and finalization
//! live in sibling modules; this file only sequences them.

use std::sync::{Arc, Mutex};

use super::super::llm::StreamStepMetaCtx;
use super::super::runner_recovery::TurnLoopState;
use super::super::runner_state::TurnDoneGuard;
use super::super::AgentManager;
use super::{finalize, setup, step};

impl AgentManager {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn execute_single_turn(
        self: &Arc<Self>,
        cid: &str,
        turn: &Arc<Mutex<super::super::live_turn::LiveTurn>>,
        prompt: &str,
        force_compact: bool,
        model_override: Option<&str>,
        read_only: bool,
        subagent_role: &str,
        subagent_run_id: &str,
    ) -> Option<(String, bool, Arc<Mutex<super::super::live_turn::LiveTurn>>)> {
        let mut done_guard = TurnDoneGuard::new(turn.clone());
        let _conv_lock = self.conv_lock(cid).lock_owned().await;

        if self.preflight_cancelled(turn, &mut done_guard) {
            return None;
        }
        let conv = match self.load_conversation(cid, turn, &mut done_guard) {
            Some(c) => c,
            None => return None,
        };
        let policy = self.derive_conversation_policy(&conv, read_only, turn);
        let provider = self.resolve_provider_config(&conv, model_override);
        let mut upstream = provider.upstream.clone();
        let cfg = provider.cfg.clone();
        let selected_model = provider.selected_model.clone();
        let display_model = provider.display_model.clone();
        let provider_label = provider.provider_label.clone();
        let conn_type = provider.conn_type.clone();

        if self
            .prepare_engine_load(
                cid,
                turn,
                &cfg,
                &mut upstream,
                &selected_model,
                &display_model,
                &conn_type,
                subagent_run_id,
                &mut done_guard,
            )
            .await
        {
            return None;
        }
        if self
            .handle_force_compaction(
                cid,
                turn,
                force_compact,
                &upstream,
                subagent_run_id,
                &mut done_guard,
            )
            .await
        {
            return None;
        }

        let initial_title = conv["title"].as_str().unwrap_or("").trim().to_string();
        let allow_ai_title = initial_title.is_empty()
            || initial_title == "New Chat"
            || initial_title.starts_with("Chat ");
        let (user_msg_id, is_first_user_msg) =
            self.persist_user_message(cid, turn, prompt, allow_ai_title, subagent_run_id);
        let assistant_msg_id = self.create_assistant_message_and_emit_start(
            cid,
            turn,
            &display_model,
            &provider_label,
            &user_msg_id,
            prompt,
        );
        let configured_compaction_limit = setup::compaction_limit_opt_from_cfg(&cfg);
        let reasoning_level = conv["reasoning_level"]
            .as_str()
            .unwrap_or("medium")
            .to_string();
        let has_prior_transcript =
            subagent_run_id.is_empty() && self.load_live_transcript(cid).is_some();
        let turn_gen_snap = self.get_turn_gen(cid);
        if self
            .await_slot_gate(
                cid,
                turn,
                &cfg,
                &upstream,
                &conn_type,
                &reasoning_level,
                is_first_user_msg,
                has_prior_transcript,
                subagent_run_id,
                &assistant_msg_id,
                &mut done_guard,
            )
            .await
        {
            return None;
        }

        let request_setup = match self
            .assemble_request(
                cid,
                &conv,
                &policy.workspace,
                read_only,
                subagent_role,
                subagent_run_id,
                &policy.approval_mode,
                policy.review_file_edits,
                prompt,
                &user_msg_id,
                &assistant_msg_id,
                is_first_user_msg,
                allow_ai_title,
                configured_compaction_limit,
                &cfg,
                &mut upstream,
                turn,
                &mut done_guard,
            )
            .await
        {
            Ok(s) => s,
            Err(()) => return None,
        };
        let run_ctx = request_setup.run_ctx;
        let mut messages = request_setup.messages;
        let is_gemini = request_setup.is_gemini;
        let base_url = request_setup.base_url;
        let api_key = request_setup.api_key;
        let extra_headers = request_setup.extra_headers;
        let model_id = request_setup.model_id;
        let turn_context_native = request_setup.turn_context_native;
        let turn_reasoning_opts = request_setup.turn_reasoning_opts;
        let tool_schemas = request_setup.tool_schemas;
        let system_prompt = request_setup.system_prompt;
        let selected_mcp_ids = request_setup.selected_mcp_ids;
        let mcp_tool_names = request_setup.mcp_tool_names;
        let compaction_limit = request_setup.compaction_limit;
        let is_local_quantized =
            request_setup.profile == super::super::prompt::PromptProfile::LocalQuantized;
        crate::util::lock_unpoison(turn).loop_detection_local = is_local_quantized;

        let mut acc = step::StepAccumulator::new();
        let mut recovery = TurnLoopState::new();
        let mut tool_breaker = super::super::runner_recovery::ToolLoopBreaker::new();
        let mut meta_ctx = StreamStepMetaCtx {
            enabled: subagent_run_id.is_empty(),
            allow_ai_title,
            meta_from_llm: false,
            meta_summary: String::new(),
            thought_meta_buf: String::new(),
            content_loop_reported: false,
        };
        let max_turn_steps = crate::util::lock_unpoison(turn)
            .max_steps_override
            .or_else(|| self.max_turn_steps_for(!subagent_run_id.is_empty()));
        let mut step_iter: u32 = 0;
        let mut silent_local_tool_steps: u32 = 0;
        // Loop state before the first iteration: each break assigns the
        // terminal values, so the initial values are only placeholders.
        // `#[allow(unused_assignments)]` — the initial values are never read
        // because every break path overwrites them first.
        #[allow(unused_assignments)]
        let mut final_status = "done".to_string();
        #[allow(unused_assignments)]
        let mut loop_error = String::new();
        #[allow(unused_assignments)]
        let mut completed_naturally = false;
        loop {
            step_iter += 1;
            if let Some((status, err, completed)) = self
                .pre_step_gate(
                    cid,
                    turn,
                    step_iter,
                    max_turn_steps,
                    &upstream,
                    &mut messages,
                    &mut recovery,
                    &mut acc.last_prompt_tokens,
                    compaction_limit,
                    is_gemini,
                    is_local_quantized,
                )
                .await
            {
                final_status = status;
                loop_error = err;
                completed_naturally = completed;
                break;
            }

            // M04 / P0-3: on the final allowed step, keep `tool_schemas` intact
            // so the KV prefix stays warm and enforce text-only synthesis via
            // `tool_choice: "none"` / Gemini `mode: "NONE"` (`force_no_tools`).
            let is_final_allowed_step = max_turn_steps.is_some_and(|limit| step_iter == limit);
            if is_final_allowed_step {
                let already_notified = messages
                    .last()
                    .and_then(|m| m["content"].as_str())
                    .is_some_and(|c| c.contains("Final allowed step reached."));
                if !already_notified {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": super::super::sanitize::format_harness_notice(
                            "Final allowed step reached. Tools are disabled for this response; summarize verified progress and state anything incomplete."
                        )
                    }));
                }
            }
            let effective_tools = &tool_schemas[..];
            let diag = self.fingerprint_request(
                cid,
                turn_gen_snap,
                step_iter,
                &model_id,
                is_gemini,
                &upstream,
                subagent_run_id,
                &messages,
                effective_tools,
                turn_reasoning_opts.as_ref(),
            );
            self.arm_step_text_reset(turn);
            let step_out = self
                .run_llm_step(
                    cid,
                    turn,
                    &upstream,
                    is_gemini,
                    &base_url,
                    &api_key,
                    &extra_headers,
                    &model_id,
                    &mut messages,
                    effective_tools,
                    is_final_allowed_step,
                    &mut meta_ctx,
                    &reasoning_level,
                    turn_reasoning_opts.as_ref(),
                    diag.pin_slot_zero,
                    &mut recovery,
                    &mut acc.last_prompt_tokens,
                )
                .await;
            let mut step = match step_out {
                Ok(s) => s,
                Err((status, err)) => {
                    if status == "__ctx_recovery__" {
                        continue;
                    }
                    final_status = status;
                    loop_error = err;
                    completed_naturally = true;
                    break;
                }
            };
            if let Some((status, err, completed)) = Self::post_step_interrupt(turn, &step, &mut acc)
            {
                final_status = status;
                loop_error = err;
                completed_naturally = completed;
                break;
            }
            self.log_step_usage(
                cid,
                step_iter,
                turn_gen_snap,
                &step,
                is_first_user_msg,
                has_prior_transcript,
                &upstream,
                subagent_run_id,
                read_only,
                &selected_mcp_ids,
                &mcp_tool_names,
                &system_prompt,
                &reasoning_level,
                acc.last_prompt_tokens,
                &diag,
            )
            .await;
            step = self.accumulate_step_usage(
                cid,
                turn,
                &messages,
                turn_context_native,
                &mut acc,
                step,
            );
            step = Self::repair_leaked_tool_markup(cid, turn, step);

            if step.tool_calls.is_empty() {
                if let Some((status, err, completed)) = self
                    .handle_no_tool_calls(
                        cid,
                        turn,
                        &run_ctx,
                        step_iter,
                        step,
                        &mut messages,
                        &mut recovery,
                        &mut acc,
                    )
                    .await
                {
                    final_status = status;
                    loop_error = err;
                    completed_naturally = completed;
                    break;
                }
                continue;
            }

            let plan_sync_emitted = self
                .process_step_tool_calls(
                    &run_ctx,
                    &step,
                    &mut messages,
                    &mut acc.active_bg_cmds,
                    &mut acc.bg_shell_states,
                    &mut acc.steps_since_plan_update,
                    &mut tool_breaker,
                )
                .await;
            // M17 / C6: forced 1-line progress nudge on LocalQuantized after 4 silent
            // tool-calling steps (suppressed if `[Plan sync]` already fired on this step).
            if is_local_quantized {
                if !step.text.trim().is_empty() || plan_sync_emitted {
                    silent_local_tool_steps = 0;
                } else {
                    silent_local_tool_steps += 1;
                    if silent_local_tool_steps >= 4 {
                        if let Some(last_msg) = messages.last_mut() {
                            if last_msg["role"].as_str() == Some("tool") {
                                let existing = last_msg["content"].as_str().unwrap_or("");
                                let nudge = super::super::sanitize::format_harness_notice(&format!(
                                    "[Progress check: {silent_local_tool_steps} tool steps elapsed. Re-anchor on your active goal (call `update_steps` if tracking a plan), avoid redundant reads, and proceed directly with the next tool call or final answer.]"
                                ));
                                last_msg["content"] =
                                    serde_json::json!(format!("{existing}\n\n{nudge}"));
                                silent_local_tool_steps = 0;
                            }
                        }
                    }
                }
            }
        }

        if !completed_naturally && final_status == "done" {
            final_status = "error".to_string();
            loop_error = "Agent loop ended unexpectedly without completing the task.".to_string();
        }

        self.finalize_turn(finalize::FinalizeInput {
            cid,
            turn,
            run_ctx: &run_ctx,
            prompt,
            subagent_run_id,
            upstream: &upstream,
            reasoning_level: &reasoning_level,
            final_status: &final_status,
            loop_error: &loop_error,
            messages: &mut messages,
            total_prompt_tokens: acc.total_prompt_tokens,
            total_completion_tokens: acc.total_completion_tokens,
            last_prompt_tokens: acc.last_prompt_tokens,
            last_completion_tokens: acc.last_completion_tokens,
            last_cache_n: acc.last_cache_n,
            last_pps: acc.last_pps,
            last_step_text: &acc.last_step_text,
            meta_summary: &meta_ctx.meta_summary,
            bg_shell_states: &mut acc.bg_shell_states,
            done_guard: &mut done_guard,
        })
        .await
    }
}
