//! One step of the turn loop: pre-step gates (limit, cancel, compaction,
//! loop notice), the LLM stream call, post-step usage accounting, leaked
//! tool-call recovery, and no-tool-call recovery retries. Extracted 1:1
//! from `execute_single_turn` (v5.21.0); the main loop in `turn.rs` calls
//! `run_step` and `handle_no_tool_calls`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::tools::{
    detect_leaked_tool_call, extract_leaked_tool_calls, format_plan_status, PreShellFileState,
};
use crate::util::lock_unpoison;

use super::super::live_turn::LiveTurn;
use super::super::llm::StreamStepMetaCtx;
use super::super::runner::MAX_TURN_STEPS;
use super::super::runner_recovery::{
    is_context_overflow_error, is_dangling_colon_text, TurnLoopState,
};
use super::super::transcript::estimate_messages_tokens;
use super::super::AgentManager;

pub(in crate::agent) struct StepAccumulator {
    pub total_prompt_tokens: i64,
    pub total_completion_tokens: i64,
    pub last_prompt_tokens: i64,
    pub last_completion_tokens: i64,
    pub last_cache_n: i64,
    pub last_pps: Option<f64>,
    pub last_step_text: String,
    pub steps_since_plan_update: u32,
    pub active_bg_cmds: HashMap<String, String>,
    pub bg_shell_states: HashMap<String, PreShellFileState>,
}

impl StepAccumulator {
    pub fn new() -> Self {
        Self {
            total_prompt_tokens: 0,
            total_completion_tokens: 0,
            last_prompt_tokens: 0,
            last_completion_tokens: 0,
            last_cache_n: 0,
            last_pps: None,
            last_step_text: String::new(),
            steps_since_plan_update: 0,
            active_bg_cmds: HashMap::new(),
            bg_shell_states: HashMap::new(),
        }
    }
}

impl AgentManager {
    pub(in crate::agent) fn max_turn_steps(&self) -> Option<u32> {
        // No step limit by default; set AGY_MAX_TURN_STEPS to a positive
        // integer only to re-impose an explicit cap.
        std::env::var("AGY_MAX_TURN_STEPS")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&n| n > 0)
            .or(MAX_TURN_STEPS)
    }

    pub(in crate::agent) fn max_turn_steps_for(&self, is_subagent: bool) -> Option<u32> {
        if is_subagent {
            const DEFAULT_SUBAGENT_MAX_STEPS: u32 = 40;
            if let Ok(raw) = std::env::var("AGY_SUBAGENT_MAX_STEPS") {
                if let Ok(n) = raw.trim().parse::<u32>() {
                    return if n == 0 { None } else { Some(n) };
                }
            }
            return Some(DEFAULT_SUBAGENT_MAX_STEPS);
        }
        self.max_turn_steps()
    }

    /// Pre-step gates for one iteration: step-limit, cancellation /
    /// queue-interruption checks, threshold auto-compaction with plan
    /// re-anchor, and loop-detection notice injection. Returns `Some`
    /// with the outcome when the loop must stop, `None` to continue.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn pre_step_gate(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        step_iter: u32,
        max_turn_steps: Option<u32>,
        upstream: &Value,
        messages: &mut Vec<Value>,
        recovery: &mut TurnLoopState,
        last_prompt_tokens: &mut i64,
        compaction_limit: usize,
        is_gemini: bool,
        is_local_quantized: bool,
    ) -> Option<(String, String, bool)> {
        if let Some(limit) = max_turn_steps {
            if step_iter > limit {
                return Some((
                    "error".to_string(),
                    format!("Turn exceeded maximum step limit ({limit})."),
                    true,
                ));
            }
        }
        {
            let g = lock_unpoison(turn);
            if g.cancelled {
                return Some(("cancelled".to_string(), String::new(), true));
            }
            if g.interrupted_for_queue {
                return Some(("done".to_string(), String::new(), true));
            }
        }

        if ((*last_prompt_tokens).max(0) as usize >= compaction_limit
            || estimate_messages_tokens(messages) >= compaction_limit)
            && recovery.try_auto_compaction()
        {
            self.compact_turn_messages(cid, turn, upstream, messages)
                .await;
            *last_prompt_tokens = 0;
            // v5.5.2: plan-recall backstop — keep the authoritative card pinned
            // in the compacted transcript so the model stays on the active step.
            let plan_steps = self.db.plan_steps_get(cid);
            if !plan_steps.is_empty() {
                messages.push(json!({
                    "role": "user",
                    "content": super::super::sanitize::format_harness_notice(&format!(
                        "[PLAN RE-ANCHOR] Context was compacted. Authoritative persisted plan — follow this row order and call `get_steps` if you need to confirm state:\n{}",
                        format_plan_status(&plan_steps)
                    )),
                }));
            }
        }

        let notice_pending =
            if super::super::loop_detector::loop_detection_enabled_for(is_local_quantized) {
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
                messages.push(json!({
                    "role": "user",
                    "content": super::super::sanitize::format_harness_notice(super::super::LOOP_RESTART_NOTICE),
                }));
            }
        }
        None
    }

    /// Run one LLM stream step, handling context-overflow recovery by
    /// compaction + retry. Returns `Err` with the terminal status/error
    /// when the loop must stop. When compaction recovers, the compacted
    /// messages are mutated in place and the caller re-issues the step
    /// (matching the original `continue` behaviour).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn run_llm_step(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        upstream: &Value,
        is_gemini: bool,
        base_url: &str,
        api_key: &str,
        extra_headers: &Value,
        model_id: &str,
        messages: &mut Vec<Value>,
        tool_schemas: &[Value],
        force_no_tools: bool,
        meta_ctx: &mut StreamStepMetaCtx,
        reasoning_level: &str,
        turn_reasoning_opts: Option<&super::super::llm::ReasoningRequestOpts>,
        pin_slot_zero: bool,
        recovery: &mut TurnLoopState,
        last_prompt_tokens: &mut i64,
    ) -> Result<super::super::llm::StepOutcome, (String, String)> {
        let step_out = if is_gemini {
            self.stream_gemini_step(
                cid,
                model_id,
                api_key,
                messages,
                tool_schemas,
                force_no_tools,
                turn,
                meta_ctx,
                reasoning_level,
            )
            .await
        } else {
            self.stream_openai_step(
                cid,
                base_url,
                api_key,
                extra_headers,
                model_id,
                messages,
                tool_schemas,
                force_no_tools,
                turn,
                meta_ctx,
                turn_reasoning_opts,
                pin_slot_zero,
            )
            .await
        };
        match step_out {
            Ok(s) => Ok(s),
            Err(e) => {
                if is_context_overflow_error(&e) && recovery.try_ctx_recovery() {
                    self.compact_turn_messages(cid, turn, upstream, messages)
                        .await;
                    *last_prompt_tokens = 0;
                    // Signal retry via a sentinel; the caller re-issues
                    // the step against the compacted messages.
                    Err(("__ctx_recovery__".to_string(), e))
                } else {
                    Err(("error".to_string(), e))
                }
            }
        }
    }

    /// Accumulate a successful step's token totals and emit its usage
    /// event (or an estimate when the provider reported no usage).
    /// Returns the (possibly repaired) step so callers can inspect
    /// `tool_calls` after leaked-call recovery.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) fn accumulate_step_usage(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        messages: &[Value],
        turn_context_native: i64,
        acc: &mut StepAccumulator,
        step: super::super::llm::StepOutcome,
    ) -> super::super::llm::StepOutcome {
        acc.total_prompt_tokens += step.prompt_tokens;
        acc.total_completion_tokens += step.completion_tokens;
        if step.prompt_tokens > 0 {
            acc.last_prompt_tokens = step.prompt_tokens;
            acc.last_completion_tokens = step.completion_tokens;
        }
        if step.cache_n > 0 {
            acc.last_cache_n = step.cache_n;
        }
        if step.predicted_per_second.is_some() {
            acc.last_pps = step.predicted_per_second;
        }
        if step.prompt_tokens > 0 || step.completion_tokens > 0 {
            let mut cu = serde_json::Map::new();
            cu.insert(
                "context_used".to_string(),
                json!(step.prompt_tokens + step.completion_tokens),
            );
            let _ = self.db.update_conversation_fields(cid, &cu);
            let mut g = lock_unpoison(turn);
            g.total_tokens = (acc.total_prompt_tokens + acc.total_completion_tokens).max(0) as u64;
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
            let est_prompt = estimate_messages_tokens(messages) as i64;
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
        step
    }

    /// Repair leaked tool-call markup in a step's text: extract recovered
    /// calls from text-only steps, or strip complete leaked calls when the
    /// step already carries native tool calls.
    pub(in crate::agent) fn repair_leaked_tool_markup(
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        mut step: super::super::llm::StepOutcome,
    ) -> super::super::llm::StepOutcome {
        if step.tool_calls.is_empty() && !step.text.is_empty() {
            let (cleaned_text, recovered_calls) = extract_leaked_tool_calls(&step.text);
            if !recovered_calls.is_empty() {
                tracing::info!(
                    "Recovered {} leaked XML/JSON tool_call(s) directly on cid={}",
                    recovered_calls.len(),
                    cid,
                );
                step.text = cleaned_text;
                step.tool_calls = recovered_calls;
                let mut g = lock_unpoison(turn);
                super::super::sanitize::strip_leaked_tool_call_from_turn(&mut g);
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
                super::super::sanitize::strip_complete_leaked_calls_from_turn(&mut g);
                let synced = g.content.clone();
                step.text = synced.clone();
                g.emit("content_sync", json!({"content": synced}));
            }
        }
        step
    }

    /// Handle a step with no tool calls: leaked-call, length, background
    /// wait, holistic plan, and dangling-colon retries. Returns `Some`
    /// with the terminal outcome when the loop must stop, `None` to
    /// continue the loop (a retry message was pushed).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn handle_no_tool_calls(
        &self,
        _cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        run_ctx: &super::super::runner_common::TurnRunCtx<'_>,
        step_iter: u32,
        step: super::super::llm::StepOutcome,
        messages: &mut Vec<Value>,
        recovery: &mut TurnLoopState,
        acc: &mut StepAccumulator,
    ) -> Option<(String, String, bool)> {
        let workspace = run_ctx.workspace.as_str();
        if let Some(leaked) = detect_leaked_tool_call(&step.text) {
            if recovery.try_leaked_retry() {
                {
                    let mut g = lock_unpoison(turn);
                    super::super::sanitize::strip_leaked_tool_call_from_turn(&mut g);
                    let synced = g.content.clone();
                    g.emit("content_sync", json!({"content": synced}));
                }
                messages.push(json!({"role": "assistant", "content": step.text}));
                messages.push(json!({
                    "role": "user",
                    "content": super::super::sanitize::format_harness_notice(&format!(
                        "Your tool call for `{leaked}` was truncated mid-stream or unclosed. Split large changes into smaller separate `{leaked}` calls (1-2 small Target/Replacement chunks per call) and re-issue natively."
                    ))
                }));
                return None;
            }
        }
        if matches!(step.finish_reason.as_str(), "length" | "truncated")
            && recovery.try_length_retry()
        {
            messages.push(json!({"role": "assistant", "content": step.text}));
            messages.push(json!({
                "role": "user",
                "content": super::super::sanitize::format_harness_notice(
                    "Your previous generation was cut short mid-response (`finish_reason=length`/stream truncation). Continue directly from where you stopped and finish any pending edits cleanly without repeating earlier text."
                )
            }));
            return None;
        }

        acc.active_bg_cmds.retain(|id, _| {
            !self
                .shell_pool
                .bg_status_snapshot(id)
                .map(|(done, _, _)| done)
                .unwrap_or(true)
        });
        let done_bg_ids: Vec<String> = acc
            .bg_shell_states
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
            self.reconcile_bg_shell_ids(turn, workspace, &mut acc.bg_shell_states, done_bg_ids)
                .await;
        }
        if !acc.active_bg_cmds.is_empty() && recovery.try_bg_wait() {
            match self
                .wait_active_bg_commands(
                    turn,
                    &mut acc.active_bg_cmds,
                    run_ctx.max_llm_tool_output_chars,
                    run_ctx.untrusted_nonce.as_deref(),
                )
                .await
            {
                None => {
                    return Some(("cancelled".to_string(), String::new(), true));
                }
                Some(msg) if !msg.is_empty() => {
                    let finished_bg: Vec<String> = acc
                        .bg_shell_states
                        .keys()
                        .filter(|id| !acc.active_bg_cmds.contains_key(*id))
                        .cloned()
                        .collect();
                    if !finished_bg.is_empty() {
                        self.reconcile_bg_shell_ids(
                            turn,
                            workspace,
                            &mut acc.bg_shell_states,
                            finished_bg,
                        )
                        .await;
                    }
                    messages.push(json!({"role": "assistant", "content": step.text}));
                    messages.push(json!({"role": "user", "content": msg}));
                    return None;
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
                    "content": super::super::sanitize::format_harness_notice(&format!(
                        "Plan steps remain open ({}). If those steps are still required, continue directly with the next tool calls and mark them `done` via `update_steps`; if the user cancelled or deferred them, mark them `skipped` via `update_steps` and conclude.",
                        incomplete_titles.join(", ")
                    ))
                }));
                return None;
            }
        }
        if step_iter > 1 && is_dangling_colon_text(&step.text) && recovery.try_dangling_retry() {
            messages.push(json!({"role": "assistant", "content": step.text}));
            messages.push(json!({
                "role": "user",
                "content": super::super::sanitize::format_harness_notice(
                    "Your reply ended with a colon introducing a next step without calling a tool. Invoke the next tool call directly now."
                )
            }));
            return None;
        }
        acc.last_step_text = step.text.clone();
        Some(("done".to_string(), String::new(), true))
    }

    /// Post-step interrupt check: when the turn was cancelled or steered
    /// after the stream returned, stop the loop with the appropriate
    /// status. Returns `Some` when the loop must stop.
    pub(in crate::agent) fn post_step_interrupt(
        turn: &Arc<Mutex<LiveTurn>>,
        step: &super::super::llm::StepOutcome,
        acc: &mut StepAccumulator,
    ) -> Option<(String, String, bool)> {
        let g = lock_unpoison(turn);
        if g.cancelled {
            return Some(("cancelled".to_string(), String::new(), true));
        }
        if g.interrupted_for_queue || step.finish_reason == "cancelled" {
            let status = if g.cancelled { "cancelled" } else { "done" };
            acc.last_step_text = step.text.clone();
            return Some((status.to_string(), String::new(), true));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::MAX_TURN_STEPS;

    #[test]
    fn default_turn_steps_are_unlimited() {
        // Intentional: no default step cap — turns run until the model
        // finishes or the user cancels. AGY_MAX_TURN_STEPS may still
        // re-impose an explicit cap.
        assert_eq!(MAX_TURN_STEPS, None);
    }
}
