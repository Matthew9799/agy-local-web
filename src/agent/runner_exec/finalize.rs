//! Turn finalization: settle the loop outcome, reconcile finished
//! background shells, persist the final assistant message and usage,
//! persist/hygiene the canonical transcript, send the done push, and
//! settle the LiveTurn and promote any queued prompt. Extracted 1:1
//! from `execute_single_turn` (v5.21.0); the main loop in `turn.rs`
//! calls `finalize_turn` once the step loop ends.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::tools::{finalize_steps, truncate_chars, PreShellFileState};
use crate::util::lock_unpoison;

use super::super::context_hygiene;
use super::super::live_turn::LiveTurn;
use super::super::runner::DONE_HISTORY_CAP;
use super::super::runner_common::TurnRunCtx;
use super::super::runner_state::TurnDoneGuard;
use super::super::sanitize::{contains_leaked_meta_tag, strip_chat_meta_tags};
use super::super::transcript::estimate_messages_tokens;
use super::super::AgentManager;

pub(in crate::agent) struct FinalizeInput<'a> {
    pub cid: &'a str,
    pub turn: &'a Arc<Mutex<LiveTurn>>,
    pub run_ctx: &'a TurnRunCtx<'a>,
    pub prompt: &'a str,
    pub subagent_run_id: &'a str,
    pub upstream: &'a Value,
    pub reasoning_level: &'a str,
    pub final_status: &'a str,
    pub loop_error: &'a str,
    pub messages: &'a mut Vec<Value>,
    pub total_prompt_tokens: i64,
    pub total_completion_tokens: i64,
    pub last_prompt_tokens: i64,
    pub last_completion_tokens: i64,
    pub last_cache_n: i64,
    pub last_pps: Option<f64>,
    pub last_step_text: &'a str,
    pub meta_summary: &'a str,
    pub bg_shell_states: &'a mut HashMap<String, PreShellFileState>,
    pub done_guard: &'a mut TurnDoneGuard,
}

impl AgentManager {
    /// Settle the turn after the step loop: persist final state, transcript
    /// hygiene, push notification, and queue promotion. Returns the next
    /// queued turn, if one was promoted.
    pub(in crate::agent) async fn finalize_turn(
        &self,
        input: FinalizeInput<'_>,
    ) -> Option<(String, bool, Arc<Mutex<LiveTurn>>)> {
        let FinalizeInput {
            cid,
            turn,
            run_ctx,
            prompt,
            subagent_run_id,
            upstream,
            reasoning_level,
            final_status,
            loop_error,
            messages,
            total_prompt_tokens,
            total_completion_tokens,
            last_prompt_tokens,
            last_completion_tokens,
            last_cache_n,
            last_pps,
            last_step_text,
            meta_summary,
            bg_shell_states,
            done_guard,
        } = input;
        let final_status_owned = final_status.to_string();
        let loop_error_owned = loop_error.to_string();
        let last_step_text_owned = last_step_text.to_string();
        let meta_summary_owned = meta_summary.to_string();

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
            self.reconcile_bg_shell_ids(turn, &run_ctx.workspace, bg_shell_states, remaining_done)
                .await;
        }
        self.refresh_turn_file_changes(turn, &run_ctx.workspace)
            .await;

        let (final_content, final_thinking, final_tools, final_steps, fin_steps_to_persist) = {
            let mut g = lock_unpoison(turn);
            let fin_steps = finalize_steps(&g.steps, &final_status_owned);
            let fin_steps_to_persist = if !fin_steps.is_empty() {
                g.steps = fin_steps.clone();
                g.emit("steps", json!({"steps": fin_steps}));
                Some(fin_steps)
            } else {
                None
            };
            if !loop_error_owned.is_empty() && g.content.is_empty() {
                g.content = format!("Error: {loop_error_owned}");
            }
            // v5.17.0: the persisted reply is the final text burst, not the
            // concatenation of every step's narration. Prefer the last
            // step's text; fall back to the live overlay only when no final
            // step produced text.
            let mut final_content = if !last_step_text_owned.trim().is_empty() {
                last_step_text_owned.clone()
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
            estimate_messages_tokens(messages) as i64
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
            Some(&final_status_owned),
        );

        let interrupted_for_queue = lock_unpoison(turn).interrupted_for_queue;
        // Persist the canonical transcript once at the turn boundary — including
        // when a turn ends cleanly for a queued steer follow-up (`interrupted_for_queue`)
        // so the steered turn enters `warm_continuation` and preserves 100% of the
        // built KV prefix instead of falling back to a cold start.
        // `save_live_transcript` strips any trailing dangling `tool_calls`.
        let final_transcript_saved = subagent_run_id.is_empty() && final_status_owned == "done";
        if final_transcript_saved && !interrupted_for_queue {
            let reply_for_transcript = {
                let raw = if !last_step_text_owned.trim().is_empty() {
                    last_step_text_owned.as_str()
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
                let shrunk = context_hygiene::clear_stale_tool_results(self, cid, messages);
                self.save_live_transcript(cid, &shrunk);
                if upstream["type"].as_str() == Some("llama_cpp") {
                    crate::llama_slots::clear_conversation_slots(&self.db, cid).await;
                }
            } else {
                self.save_live_transcript(cid, messages);
                if upstream["type"].as_str() == Some("llama_cpp") {
                    if interrupted_for_queue {
                        // A queued steer turn is about to reuse slot 0 immediately;
                        // mark slot 0 warm without paying a disk save round-trip.
                        let est_n = (last_prompt_tokens + last_completion_tokens).max(0) as u64;
                        crate::llama_slots::record_slot_0_turn_completed(&self.db, cid, est_n)
                            .await;
                    } else {
                        let save_res = crate::llama_slots::save_conversation_slot_for(
                            &self.db,
                            &self.http,
                            cid,
                            0,
                            reasoning_level,
                        )
                        .await;
                        if save_res["ok"].as_bool() != Some(true) {
                            let est_n = (last_prompt_tokens + last_completion_tokens).max(0) as u64;
                            crate::llama_slots::record_slot_0_turn_completed(&self.db, cid, est_n)
                                .await;
                        }
                    }
                }
            }
        } else if subagent_run_id.is_empty() && final_status_owned != "done" {
            // PREFIX INVARIANT: a cancelled or errored turn did NOT commit to
            // `live_transcript:{cid}`; leave the prior committed transcript
            // intact so the next prompt never rewrites earlier context.
            tracing::debug!(
                cid = %cid,
                status = %final_status_owned,
                "preserving existing live_transcript after non-done turn"
            );
        }

        if subagent_run_id.is_empty()
            && final_status_owned == "done"
            && !final_content.is_empty()
            && !interrupted_for_queue
            && !self.has_queued_prompt(cid)
        {
            self.send_turn_done_push(cid, &final_content, &meta_summary_owned)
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
            match final_status_owned.as_str() {
                "error" => g.emit(
                    "error",
                    json!({
                        "status": "error",
                        "message": if loop_error_owned.is_empty() { "Unknown error" } else { &loop_error_owned },
                        "assistant_msg_id": run_ctx.assistant_msg_id,
                    }),
                ),
                "cancelled" => g.emit(
                    "cancelled",
                    json!({
                        "status": "cancelled",
                        "assistant_msg_id": run_ctx.assistant_msg_id,
                    }),
                ),
                _ => g.emit(
                    "done",
                    json!({
                        "status": "done",
                        "assistant_msg_id": run_ctx.assistant_msg_id,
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
}
