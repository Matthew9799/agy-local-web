//! Conversation turn orchestration: queuing, the multi-step tool loop, and
//! live-turn lifecycle.
//!
//! v5.6.2 module split: pure heuristics/recovery live in `runner_recovery`,
//! the shared turn context + classifiers in `runner_common`, cold-start
//! assembly in `runner_context`, background-command tracking in `runner_bg`,
//! and approvals/tool execution/file-change bookkeeping in `runner_approvals`.
//! This file keeps only the `AgentManager` turn lifecycle and the step loop.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::providers::{clean_model_display_name, get_provider_upstream};
use crate::util::lock_unpoison;

use super::live_turn::LiveTurn;
use super::runner_approvals::ActiveTurnGuard;
use super::runner_common::TurnRunCtx;
use super::runner_context::plan_cold_start;
use super::runner_state::TurnDoneGuard;
use super::transcript::prepare_continuation_messages;
use super::AgentManager;

pub(super) const MAX_CONV_LOCKS: usize = 512;
pub(super) const MAX_LIVE_TRANSCRIPTS: usize = 128;
pub(super) const MAX_TURN_GENS: usize = 1024;
pub(super) const MAX_WF_CANCELLED: usize = 256;
pub(super) const MAX_RETAINED_FINISHED_TURNS: usize = 128;
/// Default hard cap on tool-call steps per turn. Without a cap, a model
/// emitting endless tool calls can run indefinitely (runaway GPU/cost).
/// The cap is a ceiling, not a target: normal turns finish long before it,
/// and the final allowed step strips tools so the model synthesizes an
/// answer instead of failing. `AGY_MAX_TURN_STEPS` overrides it.
pub(super) const MAX_TURN_STEPS: Option<u32> = Some(64);
pub(super) const DONE_HISTORY_CAP: usize = 64;

impl AgentManager {
    pub(super) async fn drive_conversation_turns(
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

    pub(super) async fn ensure_engine_model_loaded(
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
    pub(super) fn build_initial_turn_messages(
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

    pub(super) fn finish_turn_cancelled_early(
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
}
