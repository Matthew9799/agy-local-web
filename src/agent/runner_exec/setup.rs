//! Turn preflight and setup: early-cancel guards, conversation/policy load,
//! provider resolution, engine load / forced compaction, user-message
//! persistence, assistant-message start emission, and the llama.cpp slot gate.
//! Extracted 1:1 from `execute_single_turn` (v5.21.0); the main loop in
//! `turn.rs` calls these helpers in order.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::backups;
use crate::config::{get_default_workspace, load_config_cached};
use crate::providers::{clean_model_display_name, get_provider_upstream};
use crate::util::lock_unpoison;

use super::super::live_turn::{wait_turn_cancel, LiveTurn};
use super::super::runner_state::TurnDoneGuard;
use super::super::sanitize::clean_push_text;
use super::super::AgentManager;

pub(in crate::agent) struct ConversationPolicy {
    pub workspace: String,
    pub approval_mode: String,
    pub review_file_edits: bool,
}

pub(in crate::agent) struct ProviderConfig {
    pub selected_model: String,
    pub cfg: Value,
    pub upstream: Value,
    pub conn_type: String,
    pub display_model: String,
    pub provider_label: String,
}

impl AgentManager {
    /// Audit F1: a Stop that raced turn creation pre-cancels the fresh turn.
    /// Short-circuit before any model load / LLM call so the turn settles as
    /// cancelled instead of spending tokens on a stopped turn.
    pub(in crate::agent) fn preflight_cancelled(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        done_guard: &mut TurnDoneGuard,
    ) -> bool {
        if lock_unpoison(turn).cancelled {
            let mut g = lock_unpoison(turn);
            g.emit("cancelled", json!({"status": "cancelled"}));
            g.done = true;
            g.emit("turn_end", json!({"status": "cancelled"}));
            done_guard.disarm();
            return true;
        }
        false
    }

    pub(in crate::agent) fn load_conversation(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        done_guard: &mut TurnDoneGuard,
    ) -> Option<Value> {
        let Some(conv) = self.db.get_conversation(cid) else {
            let mut g = lock_unpoison(turn);
            g.emit("error", json!({"message": "Conversation not found"}));
            g.done = true;
            g.emit("turn_end", json!({"status": "error"}));
            done_guard.disarm();
            return None;
        };
        Some(conv)
    }

    pub(in crate::agent) fn derive_conversation_policy(
        &self,
        conv: &Value,
        read_only: bool,
        turn: &Arc<Mutex<LiveTurn>>,
    ) -> ConversationPolicy {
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
        ConversationPolicy {
            workspace,
            approval_mode,
            review_file_edits,
        }
    }

    pub(in crate::agent) fn resolve_provider_config(
        &self,
        conv: &Value,
        model_override: Option<&str>,
    ) -> ProviderConfig {
        let selected_model = model_override
            .filter(|s| !s.is_empty())
            .or_else(|| conv["model"].as_str().filter(|s| !s.is_empty()))
            .unwrap_or("");
        let conv_backend = conv["backend"].as_str().unwrap_or("primary");
        let mut cfg = load_config_cached(&self.db);
        if conv_backend == "gemini" && cfg["provider"]["type"].as_str() != Some("gemini") {
            let gk = super::super::llm::get_gemini_api_key(&self.db);
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("type".to_string(), json!("gemini"));
                p.insert("api_key".to_string(), json!(gk));
                let gm =
                    if !selected_model.is_empty() && !selected_model.eq_ignore_ascii_case("auto") {
                        selected_model
                    } else {
                        "gemini-2.5-flash"
                    };
                p.insert("model".to_string(), json!(gm));
            }
        } else if !selected_model.is_empty() && !selected_model.eq_ignore_ascii_case("auto") {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("model".to_string(), json!(selected_model));
            }
            if cfg["provider"]["type"].as_str() == Some("strata") {
                if let Some(s) = cfg.get_mut("strata").and_then(|v| v.as_object_mut()) {
                    s.insert("model".to_string(), json!(selected_model));
                }
            }
        }
        let upstream = get_provider_upstream(&cfg);

        let conn_type = upstream["type"].as_str().unwrap_or("openai").to_string();
        let active_model = upstream["model"].as_str().unwrap_or("default").to_string();
        let display_model = clean_model_display_name(&active_model);
        let provider_label = upstream["label"].as_str().unwrap_or("Local").to_string();

        ProviderConfig {
            selected_model: selected_model.to_string(),
            cfg,
            upstream,
            conn_type,
            display_model,
            provider_label,
        }
    }

    /// Load the engine model for local engines, then re-check cancellation.
    /// Returns `true` when the turn was cancelled and the early-cancel path
    /// has already settled it.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn prepare_engine_load(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        cfg: &Value,
        upstream: &mut Value,
        selected_model: &str,
        display_model: &str,
        conn_type: &str,
        subagent_run_id: &str,
        done_guard: &mut TurnDoneGuard,
    ) -> bool {
        if matches!(
            conn_type,
            "strata" | "llama_cpp" | "ollama" | "lm_studio" | "vllm"
        ) {
            self.ensure_engine_model_loaded(turn, cfg, upstream, selected_model, display_model)
                .await;
            if lock_unpoison(turn).cancelled {
                self.finish_turn_cancelled_early(cid, turn, "", subagent_run_id, done_guard);
                return true;
            }
        }
        false
    }

    /// Run a forced compaction, then re-check cancellation. Returns `true`
    /// when the turn was cancelled and the early-cancel path has settled it.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn handle_force_compaction(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        force_compact: bool,
        upstream: &Value,
        subagent_run_id: &str,
        done_guard: &mut TurnDoneGuard,
    ) -> bool {
        if !force_compact {
            return false;
        }
        lock_unpoison(turn).emit(
            "compaction",
            json!({"active": true, "mode": "manual", "detail": "Compacting conversation state…"}),
        );
        self.perform_compaction(cid, upstream).await;
        lock_unpoison(turn).emit("compaction", json!({"active": false, "mode": "manual"}));
        if lock_unpoison(turn).cancelled {
            self.finish_turn_cancelled_early(cid, turn, "", subagent_run_id, done_guard);
            return true;
        }
        false
    }

    /// Persist the user's prompt (top-level turns only) and return
    /// `(user_msg_id, is_first_user_msg)`. First-message auto titles are
    /// authoritative and skip the LLM summary pass.
    pub(in crate::agent) fn persist_user_message(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        prompt: &str,
        allow_ai_title: bool,
        subagent_run_id: &str,
    ) -> (String, bool) {
        let mut user_msg_id = String::new();
        let mut is_first_user_msg = false;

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
        (user_msg_id, is_first_user_msg)
    }

    /// Create the streaming assistant message row and emit the turn `start`
    /// event, restoring any persisted plan steps that are still open.
    pub(in crate::agent) fn create_assistant_message_and_emit_start(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        display_model: &str,
        provider_label: &str,
        user_msg_id: &str,
        prompt: &str,
    ) -> String {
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

        let persisted = self.db.plan_steps_get(cid);
        {
            let mut g = lock_unpoison(turn);
            if !persisted.is_empty()
                && persisted.iter().any(|s| {
                    !crate::tools::is_complete_step_status(s["status"].as_str().unwrap_or(""))
                })
            {
                g.steps = persisted.clone();
                g.emit("steps", json!({"steps": persisted}));
            }
            g.assistant_msg_id = assistant_msg_id.clone();
            g.model_label = display_model.to_string();
            g.provider_label = provider_label.to_string();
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
        assistant_msg_id
    }

    /// Log the turn-start diagnostics and run the llama.cpp slot gate
    /// (Tier 2 per-conversation restore, else the blocking golden-prefill
    /// gate). Returns `true` when the turn was cancelled and the
    /// early-cancel path has settled it.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn await_slot_gate(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        cfg: &Value,
        upstream: &Value,
        conn_type: &str,
        reasoning_level: &str,
        is_first_user_msg: bool,
        has_prior_transcript: bool,
        subagent_run_id: &str,
        assistant_msg_id: &str,
        done_guard: &mut TurnDoneGuard,
    ) -> bool {
        // v5.9.0: golden-prefill gate — before the first request of a boot,
        // make sure the static system prefix is warm in slot 0 (restore the
        // baked file or bake it on first run) so the very first turn starts
        // with a near-100% prefix cache hit instead of a full prefill.
        //
        // v5.10.0: when `llama_golden_blocking` is ON (default) the gate is
        // BLOCKING: the turn waits for the bake/restore to finish (emitting
        // `golden_prefill` progress events the UI renders as a banner with a
        // progress bar) instead of racing the first request against a cold
        // slot. The UI additionally pre-flights this via
        // /api/llama-slots/ensure before enabling Send, so in practice the
        // bake usually completes before the user's message is even sent; this
        // path is the server-side guarantee (and covers re-bakes after a
        // stale prefix hash, e.g. MCP list or persona changes).
        let last_active_cid_snap = lock_unpoison(&self.last_active_cid).clone();
        let turn_gen_snap = self.get_turn_gen(cid);
        tracing::info!(
            fn_name = "execute_single_turn",
            cid = %cid,
            turn_gen = turn_gen_snap,
            is_first_user_msg,
            has_prior_transcript,
            last_active_cid = %last_active_cid_snap,
            reasoning_level = %reasoning_level,
            conn_type = %conn_type,
            active_slot_conv = ?crate::llama_slots::active_slot_conversation(),
            golden_ready = crate::llama_slots::golden_ready_this_run(),
            compaction_limit = compaction_limit_from_cfg(cfg),
            "kv_diag: turn_start"
        );
        if upstream["type"].as_str() == Some("llama_cpp") && subagent_run_id.is_empty() {
            // Tier 2 (per-conversation KV cache): restore this chat's saved slot
            // if available (or keep it if already hot in slot 0). Only fall back
            // to Tier 1 golden prefill when no valid conversation snapshot exists
            // AND this is not already the continuing active chat on slot 0.
            let conv_restore = crate::llama_slots::ensure_conversation_slot_restored(
                &self.db,
                &self.http,
                cid,
                reasoning_level,
            )
            .await;
            let conv_warm = conv_restore["restored"].as_bool().unwrap_or(false);
            let slot_busy = conv_restore["busy"].as_bool().unwrap_or(false);
            let same_continuing_chat =
                has_prior_transcript && last_active_cid_snap == cid && !is_first_user_msg;
            tracing::info!(
                fn_name = "execute_single_turn",
                cid = %cid,
                turn_gen = turn_gen_snap,
                conv_warm,
                slot_busy,
                same_continuing_chat,
                conv_restore = %conv_restore,
                "kv_diag: slot_gate"
            );
            if conv_warm || slot_busy || same_continuing_chat {
                if same_continuing_chat && !conv_warm && !slot_busy {
                    crate::llama_slots::record_slot_event(
                        "runner_slot_gate",
                        format!("skip_golden_for_continuing_chat cid={cid}"),
                    );
                    tracing::info!(
                        cid = %cid,
                        turn_gen = turn_gen_snap,
                        "kv_diag: skipping golden prefill restore to preserve continuing chat's warm slot 0 KV cache"
                    );
                }
                if conv_warm && crate::llama_slots::golden_blocking_enabled(&self.db) {
                    lock_unpoison(turn).emit(
                        "golden_prefill",
                        json!({"done": true, "ok": true, "result": conv_restore}),
                    );
                }
            } else if crate::llama_slots::golden_blocking_enabled(&self.db) {
                loop {
                    if lock_unpoison(turn).cancelled {
                        break;
                    }
                    let mut waited =
                        std::pin::pin!(crate::llama_slots::ensure_golden_prefill_blocking_for(
                            &self.db,
                            &self.http,
                            reasoning_level,
                        ));
                    let retry_in_flight = loop {
                        tokio::select! {
                            _ = wait_turn_cancel(turn) => {
                                lock_unpoison(turn).emit(
                                    "golden_prefill",
                                    json!({"done": true, "ok": false, "cancelled": true}),
                                );
                                break false;
                            }
                            res = &mut waited => {
                                if res["in_flight"].as_bool().unwrap_or(false) {
                                    break true;
                                }
                                let ok = res["ok"].as_bool().unwrap_or(false);
                                lock_unpoison(turn).emit(
                                    "golden_prefill",
                                    json!({"done": true, "ok": ok, "result": res}),
                                );
                                break false;
                            }
                            _ = tokio::time::sleep(Duration::from_millis(400)) => {
                                let prog = crate::llama_slots::golden_progress(&self.db);
                                lock_unpoison(turn).emit(
                                    "golden_prefill",
                                    json!({"done": false, "progress": prog}),
                                );
                            }
                        }
                    };
                    if !retry_in_flight {
                        break;
                    }
                    tokio::select! {
                        _ = wait_turn_cancel(turn) => break,
                        _ = tokio::time::sleep(Duration::from_millis(400)) => {}
                    }
                }
            } else {
                crate::llama_slots::ensure_golden_prefill_for(
                    &self.db,
                    &self.http,
                    reasoning_level,
                )
                .await;
            }
            if lock_unpoison(turn).cancelled {
                self.finish_turn_cancelled_early(
                    cid,
                    turn,
                    assistant_msg_id,
                    subagent_run_id,
                    done_guard,
                );
                return true;
            }
        }
        false
    }
}

pub(super) fn compaction_limit_opt_from_cfg(cfg: &Value) -> Option<usize> {
    cfg["agent"]["compaction_token_threshold"]
        .as_i64()
        .or_else(|| cfg["provider"]["compaction_token_threshold"].as_i64())
        .filter(|t| *t >= 4_000)
        .map(|t| t as usize)
}

pub(super) fn compaction_limit_from_cfg(cfg: &Value) -> usize {
    compaction_limit_opt_from_cfg(cfg).unwrap_or(96_000)
}
