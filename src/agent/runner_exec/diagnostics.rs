//! Per-step KV/prefix diagnostics for the turn loop: request fingerprinting
//! and mutation logging before each LLM call, and cache-usage accounting
//! after each step. Extracted 1:1 from `execute_single_turn` (v5.21.0);
//! the main loop in `turn.rs` calls these helpers around each stream call.

use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::util::lock_unpoison;

use super::super::kv_diag::{PrefixDiff, RequestFingerprint};
use super::super::live_turn::LiveTurn;
use super::super::AgentManager;

pub(in crate::agent) struct StepDiagnostics {
    pub req_fp: RequestFingerprint,
    pub prefix_diff: PrefixDiff,
    pub reasoning_desc: String,
    pub pin_slot_zero: bool,
}

impl AgentManager {
    /// Fingerprint the outgoing request and log prefix mutation / step-1
    /// diagnostics before sending it.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) fn fingerprint_request(
        &self,
        cid: &str,
        turn_gen_snap: u64,
        step_iter: u32,
        model_id: &str,
        is_gemini: bool,
        upstream: &Value,
        subagent_run_id: &str,
        messages: &[Value],
        tool_schemas: &[Value],
        turn_reasoning_opts: Option<&super::super::llm::ReasoningRequestOpts>,
    ) -> StepDiagnostics {
        // The advertised tool set is FIXED for the whole turn (all enabled
        // MCP schemas up front), so every step sends byte-identical tools —
        // the KV cache prefix stays valid across steps and turns.
        *lock_unpoison(&self.last_active_cid) = cid.to_string();
        // v5.17.3 sticky: arm the per-step burst reset so the first
        // visible chunk of this step replaces the previous burst in
        // LiveTurn::content (see apply_stream_text_chunk). A step that
        // emits no text leaves the flag unset and the previous burst
        // intact.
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
        let req_fp = super::super::kv_diag::build_fingerprint(
            cid,
            turn_gen_snap,
            step_iter,
            model_id,
            pin_slot_zero,
            messages,
            tool_schemas,
            &reasoning_desc,
        );
        let req_sys_sha = req_fp.sys_sha.clone();
        let req_tools_sha = req_fp.tools_sha.clone();
        let req_tools_count = req_fp.tools_count;
        let req_msg_count = req_fp.msg_count;
        let req_msg_bytes = req_fp.total_msg_bytes;
        let prefix_diff = if subagent_run_id.is_empty() {
            super::super::kv_diag::record_and_diff_request(req_fp.clone())
        } else {
            super::super::kv_diag::PrefixDiff::default()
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
        StepDiagnostics {
            req_fp,
            prefix_diff,
            reasoning_desc,
            pin_slot_zero,
        }
    }

    /// Arm the per-step sticky burst reset on the live turn.
    pub(in crate::agent) fn arm_step_text_reset(&self, turn: &Arc<Mutex<LiveTurn>>) {
        lock_unpoison(turn).step_text_started = false;
    }

    /// Log the golden-turn cache result for a first-step llama.cpp turn and
    /// the post-step KV usage diagnostics.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn log_step_usage(
        &self,
        cid: &str,
        step_iter: u32,
        turn_gen_snap: u64,
        step: &super::super::llm::StepOutcome,
        is_first_user_msg: bool,
        has_prior_transcript: bool,
        upstream: &Value,
        subagent_run_id: &str,
        read_only: bool,
        selected_mcp_ids: &[String],
        mcp_tool_names: &[String],
        system_prompt: &str,
        reasoning_level: &str,
        last_prompt_tokens: i64,
        diag: &StepDiagnostics,
    ) {
        let _ = reasoning_level;
        if step_iter == 1
            && is_first_user_msg
            && !has_prior_transcript
            && upstream["type"].as_str() == Some("llama_cpp")
            && subagent_run_id.is_empty()
            && !read_only
            && selected_mcp_ids.is_empty()
            && step.prompt_tokens >= 1024
            && system_prompt.starts_with(&crate::agent::build_golden_system_prompt_with_mcp(
                &self.db,
                Some(mcp_tool_names),
            ))
        {
            crate::llama_slots::record_golden_turn_cache_result(step.prompt_tokens, step.cache_n);
        }
        if subagent_run_id.is_empty() {
            super::super::kv_diag::record_step_usage(cid, step.prompt_tokens, step.cache_n);
            let prev_pt = if step_iter > 1 {
                last_prompt_tokens
            } else {
                diag.prefix_diff.prev_prompt_tokens
            };
            let re_prefilled = (step.prompt_tokens - step.cache_n).max(0);
            let hit_pct = if step.prompt_tokens > 0 {
                (step.cache_n as f64 / step.prompt_tokens as f64) * 100.0
            } else {
                0.0
            };
            let unexpected_local_miss = upstream["type"].as_str() == Some("llama_cpp")
                && step.prompt_tokens >= 1024
                && (step.cache_n == 0 || (prev_pt > 0 && step.cache_n + 256 < prev_pt));
            let unexpected_remote_miss = upstream["type"].as_str() != Some("llama_cpp")
                && step.prompt_tokens >= 1024
                && prev_pt > 0
                && step.cache_n + 256 < prev_pt;
            if unexpected_local_miss {
                let live_slot_after = crate::llama_slots::snapshot_slot_0_diag(&self.db).await;
                crate::llama_slots::record_slot_event(
                    "kv_cache_miss",
                    format!(
                        "cid={cid} gen={turn_gen_snap} step={step_iter} pt={} cache_n={} prev_pt={prev_pt} mutated={}",
                        step.prompt_tokens,
                        step.cache_n,
                        diag.prefix_diff.is_mutated()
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
                    same_cid_as_prev_slot_req = diag.prefix_diff.same_cid_as_prev_slot_req,
                    prev_slot_cid = %diag.prefix_diff.prev_slot_cid,
                    prefix_mutated = diag.prefix_diff.is_mutated(),
                    mutated_fields = ?diag.prefix_diff.mutated_fields,
                    first_diff_msg_idx = ?diag.prefix_diff.first_diff_msg_idx,
                    diff_detail = %diag.prefix_diff.diff_detail,
                    sys_sha = %diag.req_fp.sys_sha,
                    tools_sha = %diag.req_fp.tools_sha,
                    reasoning = %diag.reasoning_desc,
                    live_slot_after = %live_slot_after,
                    recent_slot_events = ?crate::llama_slots::recent_slot_events(24),
                    "kv_diag: KV_CACHE_MISS detected"
                );
            } else if unexpected_remote_miss {
                tracing::warn!(
                    fn_name = "execute_single_turn",
                    cid = %cid,
                    turn_gen = turn_gen_snap,
                    step = step_iter,
                    provider = upstream["type"].as_str().unwrap_or("unknown"),
                    prompt_tokens = step.prompt_tokens,
                    cache_n = step.cache_n,
                    prev_prompt_tokens = prev_pt,
                    re_prefilled_tokens = re_prefilled,
                    hit_pct = format!("{hit_pct:.1}%"),
                    prefix_mutated = diag.prefix_diff.is_mutated(),
                    mutated_fields = ?diag.prefix_diff.mutated_fields,
                    "kv_diag: REMOTE_CACHE_MISS detected"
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
                    msg_count = diag.req_fp.msg_count,
                    prefix_mutated = diag.prefix_diff.is_mutated(),
                    mutated_fields = ?diag.prefix_diff.mutated_fields,
                    first_diff_msg_idx = ?diag.prefix_diff.first_diff_msg_idx,
                    diff_detail = %diag.prefix_diff.diff_detail,
                    "kv_diag: PROMPT_TOKENS_DROPPED"
                );
            }
        }
    }
}
