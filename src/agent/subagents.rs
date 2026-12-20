//! Autonomous subagent lifecycle, batch orchestration, steering, and cancellation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::config::{get_default_workspace, load_config_cached};
use crate::strata::get_full_status_cached;
use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::live_turn::LiveTurn;
use super::AgentManager;

/// RAII concurrency slot guard for `AgentManager::subagent_running_count`.
/// Guarantees the counter is decremented and waiting subagents are notified
/// even if a task is cancelled or panics.
struct SubagentSlotGuard {
    mgr: Arc<AgentManager>,
}

impl Drop for SubagentSlotGuard {
    fn drop(&mut self) {
        self.mgr
            .subagent_running_count
            .fetch_sub(1, Ordering::SeqCst);
        self.mgr.subagent_slot_notify.notify_waiters();
    }
}

impl AgentManager {
    pub fn subagents_enabled(&self) -> bool {
        self.db
            .get_setting("subagents_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn native_subagents_enabled(&self) -> bool {
        if self.subagents_max_parallel() == 0 {
            return false;
        }
        self.db
            .get_setting("native_subagents_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn orchestrator_only_enabled(&self) -> bool {
        self.db
            .get_setting("subagents_orchestrator_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// v5.9.0: toggle for injecting the `<mandatory_notes>` block into every
    /// system prompt (default ON). Low-spec llama.cpp devices disable it to
    /// shrink the shared static prefix so the golden prefill bakes/restores
    /// faster (see build_system_prompt + llama_slots.rs).
    pub fn mandatory_notes_enabled(&self) -> bool {
        self.db
            .get_setting(super::prompt::MANDATORY_NOTES_SETTING_KEY)
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn subagents_max_parallel(&self) -> usize {
        self.db
            .get_setting("subagents_max_parallel")
            .and_then(|v| v.as_i64())
            .unwrap_or(2)
            .clamp(0, 8) as usize
    }

    #[allow(clippy::too_many_arguments)]
    pub fn launch_subagent(
        self: &Arc<Self>,
        parent_cid: &str,
        prompt: &str,
        title: &str,
        batch_id: &str,
        role: &str,
        model: &str,
        workspace: &str,
        read_only: bool,
    ) -> Result<Value, String> {
        if self.subagents_max_parallel() == 0
            || (!self.subagents_enabled() && !self.native_subagents_enabled())
        {
            return Err("Subagents are disabled in settings".to_string());
        }
        let parent = self
            .db
            .get_conversation(parent_cid)
            .ok_or_else(|| "Parent conversation not found".to_string())?;
        let parent_ws = parent["workspace"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(get_default_workspace);
        let ws = if !workspace.trim().is_empty() {
            crate::tools::resolve_workspace_path(
                workspace.trim(),
                &parent_ws,
                false,
                true,
                Some(self.db.db_dir()),
            )
            .map(|p| p.display().to_string())?
        } else {
            parent_ws
        };
        let eff_title = if !title.is_empty() {
            title.to_string()
        } else if !role.is_empty() {
            role.to_string()
        } else {
            truncate_chars(prompt, 48)
        };
        let child_model = if !model.is_empty() {
            model
        } else {
            parent["model"].as_str().unwrap_or("")
        };
        let parent_mcps: Vec<String> = parent["mcp_servers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let parent_allow_all = parent["allow_all_tools"].as_bool().unwrap_or(false);
        let parent_allow_outside = parent["allow_outside_reads"].as_bool().unwrap_or(false);
        let parent_review_edits = parent["review_file_edits"].as_bool().unwrap_or(true);
        let (child_allow_all, child_allow_outside, child_review_edits) = if read_only {
            (false, parent_allow_outside, true)
        } else {
            (parent_allow_all, parent_allow_outside, parent_review_edits)
        };
        let child_mcps: &[String] = if read_only { &[] } else { &parent_mcps };
        let child_conv = self
            .db
            .create_conversation(
                &format!("[Subagent] {eff_title}"),
                &ws,
                parent["proxy_mode"].as_str().unwrap_or("auto"),
                parent["backend"].as_str().unwrap_or("auto"),
                child_model,
                parent["persona_id"].as_str().unwrap_or(""),
                true,
                child_allow_all,
                child_allow_outside,
                child_review_edits,
                child_mcps,
                "medium",
            )
            .map_err(|e| e.to_string())?;
        let child_cid = child_conv["id"].as_str().unwrap_or("").to_string();
        let child_owner = parent["owner_username"].as_str().unwrap_or("").to_string();
        if !child_owner.is_empty() {
            self.db.set_conversation_owner(&child_cid, &child_owner);
        }
        let run = self
            .db
            .subagent_run_create(
                parent_cid, &eff_title, prompt, &child_cid, batch_id, role, model, &ws, "subagent",
            )
            .map_err(|e| {
                self.db.delete_conversation(&child_cid);
                e.to_string()
            })?;
        let rid = run["id"].as_str().unwrap_or("").to_string();
        self.db.subagent_run_set_read_only(&rid, read_only);
        let run = self.db.subagent_run_get(&rid).unwrap_or(run);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        lock_unpoison(&self.subagent_cancels)
            .insert(rid.clone(), (cancel_flag.clone(), notify.clone()));

        if let Some(parent_turn) = lock_unpoison(&self.turns).get(parent_cid).cloned() {
            lock_unpoison(&parent_turn).emit("subagent_update", json!({"run": run}));
        }

        let this = self.clone();
        let rid_c = rid.clone();
        let parent_c = parent_cid.to_string();
        let child_c = child_cid.clone();
        let prompt_c = prompt.to_string();
        let role_c = role.to_string();
        let model_c = model.to_string();

        let handle = tokio::spawn(async move {
            this.run_subagent_task(
                rid_c,
                parent_c,
                child_c,
                prompt_c,
                role_c,
                model_c,
                read_only,
                cancel_flag,
                notify,
            )
            .await;
        });
        lock_unpoison(&self.subagent_tasks).insert(rid.clone(), handle);

        Ok(self
            .db
            .subagent_run_get(&rid)
            .unwrap_or_else(|| json!({"id": rid})))
    }

    fn emit_subagent_update_to_parent(&self, parent_cid: &str, rid: &str) {
        if let Some(parent_turn) = lock_unpoison(&self.turns).get(parent_cid).cloned() {
            if let Some(run) = self.db.subagent_run_get(rid) {
                lock_unpoison(&parent_turn).emit("subagent_update", json!({"run": run}));
            }
        }
    }

    pub(super) fn update_subagent_stage(&self, rid: &str, stage: &str) {
        if rid.is_empty() || stage.is_empty() {
            return;
        }
        if let Some(run) = self
            .db
            .subagent_run_update(rid, None, None, None, Some(stage), None)
        {
            if let Some(parent_cid) = run["parent_conversation_id"].as_str() {
                if !parent_cid.is_empty() {
                    if let Some(parent_turn) = lock_unpoison(&self.turns).get(parent_cid).cloned() {
                        lock_unpoison(&parent_turn).emit("subagent_update", json!({"run": run}));
                    }
                }
            }
        }
    }

    /// Acquire a dynamic concurrency slot respecting `effective_limit`, waking
    /// immediately if `cancel_flag` is set.
    async fn acquire_subagent_slot(
        self: &Arc<Self>,
        rid: &str,
        parent_cid: &str,
        effective_limit: usize,
        cancel_flag: &AtomicBool,
        cancel_notify: &Notify,
    ) -> Option<SubagentSlotGuard> {
        let limit = effective_limit.max(1);
        let mut marked_queued = false;
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                return None;
            }
            let notified = self.subagent_slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let cur = self.subagent_running_count.load(Ordering::SeqCst);
            if cur < limit {
                if self
                    .subagent_running_count
                    .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return Some(SubagentSlotGuard { mgr: self.clone() });
                }
                continue;
            }
            if !marked_queued {
                marked_queued = true;
                self.db.subagent_run_update(
                    rid,
                    Some("queued"),
                    None,
                    None,
                    Some("Waiting for parallel worker slot…"),
                    None,
                );
                self.emit_subagent_update_to_parent(parent_cid, rid);
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = cancel_notify.notified() => {
                    if cancel_flag.load(Ordering::SeqCst) {
                        return None;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_subagent_task(
        self: Arc<Self>,
        rid: String,
        parent_cid: String,
        child_cid: String,
        prompt: String,
        role: String,
        model: String,
        read_only: bool,
        cancel_flag: Arc<AtomicBool>,
        notify: Arc<Notify>,
    ) {
        struct SubagentCleanupGuard {
            mgr: Arc<AgentManager>,
            rid: String,
            child_cid: String,
            counted_active: bool,
            completed: bool,
            inserted_turns: Vec<Arc<Mutex<LiveTurn>>>,
            relay: Option<tokio::task::JoinHandle<()>>,
        }
        impl Drop for SubagentCleanupGuard {
            fn drop(&mut self) {
                if let Some(r) = self.relay.take() {
                    r.abort();
                }
                if !self.completed {
                    if let Some(cur) = self.mgr.db.subagent_run_get(&self.rid) {
                        if matches!(cur["status"].as_str(), Some("queued" | "running")) {
                            self.mgr.db.subagent_run_update(
                                &self.rid,
                                Some("error"),
                                None,
                                Some("Subagent terminated unexpectedly"),
                                None,
                                None,
                            );
                        }
                    }
                }
                if self.counted_active {
                    let mut cnt = lock_unpoison(&self.mgr.active_turns);
                    *cnt = cnt.saturating_sub(1);
                }
                lock_unpoison(&self.mgr.held_subagent_locks).remove(&self.rid);
                lock_unpoison(&self.mgr.subagent_tasks).remove(&self.rid);
                lock_unpoison(&self.mgr.subagent_cancels).remove(&self.rid);
                if !self.inserted_turns.is_empty() {
                    let mut turns = lock_unpoison(&self.mgr.turns);
                    if let Some(cur) = turns.get(&self.child_cid) {
                        if self.inserted_turns.iter().any(|t| Arc::ptr_eq(cur, t)) {
                            turns.remove(&self.child_cid);
                        }
                    }
                }
                lock_unpoison(&self.mgr.queues).remove(&self.child_cid);
            }
        }

        let mut cleanup = SubagentCleanupGuard {
            mgr: self.clone(),
            rid: rid.clone(),
            child_cid: child_cid.clone(),
            counted_active: false,
            completed: false,
            inserted_turns: Vec::new(),
            relay: None,
        };

        if cancel_flag.load(Ordering::SeqCst) {
            self.finish_cancelled_subagent(&rid, &parent_cid);
            return;
        }

        let cfg = load_config_cached(&self.db);
        let is_strata = cfg["provider"]["type"]
            .as_str()
            .map(|s| s.eq_ignore_ascii_case("strata"))
            .unwrap_or(false);
        let single_slot = if is_strata {
            let st = get_full_status_cached(&self.http, &cfg).await;
            st.get("desktop_reachable").and_then(|v| v.as_bool()) == Some(true)
                && st.get("concurrency_serving").and_then(|v| v.as_i64()) == Some(1)
        } else {
            false
        };

        let effective_limit = if single_slot {
            1
        } else {
            self.subagents_max_parallel().max(1)
        };

        let Some(_concurrency_guard) = self
            .acquire_subagent_slot(&rid, &parent_cid, effective_limit, &cancel_flag, &notify)
            .await
        else {
            self.finish_cancelled_subagent(&rid, &parent_cid);
            return;
        };

        let _slot_guard = if single_slot {
            lock_unpoison(&self.held_subagent_locks).insert(rid.clone());
            let mut lock_fut = std::pin::pin!(self.single_slot_subagent_lock.lock());
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if cancel_flag.load(Ordering::SeqCst) {
                    self.finish_cancelled_subagent(&rid, &parent_cid);
                    return;
                }
                tokio::select! {
                    guard = &mut lock_fut => break Some(guard),
                    _ = &mut notified => {
                        if cancel_flag.load(Ordering::SeqCst) {
                            self.finish_cancelled_subagent(&rid, &parent_cid);
                            return;
                        }
                    }
                }
            }
        } else {
            None
        };

        if cancel_flag.load(Ordering::SeqCst) {
            self.finish_cancelled_subagent(&rid, &parent_cid);
            return;
        }

        self.db
            .subagent_run_update(&rid, Some("running"), None, None, Some("running"), None);
        self.emit_subagent_update_to_parent(&parent_cid, &rid);

        {
            let mut cnt = lock_unpoison(&self.active_turns);
            *cnt += 1;
            cleanup.counted_active = true;
        }

        let mut cur_prompt = prompt;
        let mut final_err = String::new();
        let mut total_tokens = 0u64;

        let (final_cancelled, out_text) = loop {
            let gen = {
                let mut gens = lock_unpoison(&self.turn_gens);
                let n = gens.get(&child_cid).copied().unwrap_or(0) + 1;
                gens.insert(child_cid.clone(), n);
                n
            };
            let turn = Arc::new(Mutex::new(LiveTurn::new(
                &child_cid,
                gen,
                &cur_prompt,
                false,
            )));
            lock_unpoison(&self.turns).insert(child_cid.clone(), turn.clone());
            cleanup.inserted_turns.push(turn.clone());

            let turn_cancel = lock_unpoison(&turn).cancel_notify.clone();
            let turn_for_relay = turn.clone();
            let flag_for_relay = cancel_flag.clone();
            let notify_c = notify.clone();
            if let Some(old_relay) = cleanup.relay.take() {
                old_relay.abort();
            }
            cleanup.relay = Some(tokio::spawn(async move {
                loop {
                    let notified = notify_c.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if flag_for_relay.load(Ordering::SeqCst) {
                        lock_unpoison(&turn_for_relay).cancelled = true;
                        turn_cancel.notify_waiters();
                        break;
                    }
                    notified.await;
                }
            }));

            Box::pin(self.execute_single_turn(
                &child_cid,
                &turn,
                &cur_prompt,
                false,
                if model.is_empty() {
                    None
                } else {
                    Some(model.as_str())
                },
                read_only,
                &role,
                &rid,
            ))
            .await;

            if let Some(r) = cleanup.relay.take() {
                r.abort();
            }
            self.touch_activity();

            let (turn_cancelled, turn_out, turn_toks, assist_id) = {
                let g = lock_unpoison(&turn);
                (
                    g.cancelled,
                    g.content.clone(),
                    g.total_tokens,
                    g.assistant_msg_id.clone(),
                )
            };
            total_tokens = total_tokens.saturating_add(turn_toks);
            let cancelled_now = turn_cancelled || cancel_flag.load(Ordering::SeqCst);

            let msg_status = if !assist_id.is_empty() {
                self.db
                    .get_messages(&child_cid)
                    .into_iter()
                    .find(|m| m["id"].as_str() == Some(assist_id.as_str()))
                    .and_then(|m| m["status"].as_str().map(String::from))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if msg_status == "error" {
                final_err = turn_out.clone();
                break (cancelled_now, turn_out);
            }
            if cancelled_now {
                break (true, turn_out);
            }
            let next_steer = {
                let mut qs = lock_unpoison(&self.queues);
                let item = qs.get_mut(&child_cid).and_then(|q| q.pop_front());
                if qs.get(&child_cid).map(|q| q.is_empty()).unwrap_or(false) {
                    qs.remove(&child_cid);
                }
                item
            };
            if let Some((next_p, _)) = next_steer {
                cur_prompt = next_p;
            } else {
                break (false, turn_out);
            }
        };

        let status = if final_cancelled {
            "cancelled"
        } else if !final_err.is_empty() {
            "error"
        } else {
            "done"
        };

        let (child_snaps, child_order) = {
            let mut snaps = std::collections::HashMap::new();
            let mut order = Vec::new();
            for t in &cleanup.inserted_turns {
                let mut g = lock_unpoison(t);
                for p in &g.edited_file_order {
                    if !snaps.contains_key(p) {
                        if let Some(s) = g.file_snapshots.get(p) {
                            snaps.insert(p.clone(), s.clone());
                            order.push(p.clone());
                        }
                    }
                }
                for (p, s) in g.file_snapshots.drain() {
                    if !snaps.contains_key(&p) {
                        snaps.insert(p.clone(), s);
                        order.push(p);
                    }
                }
                g.file_snapshots.shrink_to_fit();
            }
            (snaps, order)
        };
        if !child_snaps.is_empty() {
            self.merge_subagent_file_changes(&parent_cid, child_snaps, child_order)
                .await;
        }

        self.db.subagent_run_update(
            &rid,
            Some(status),
            if status == "done" {
                Some(&out_text)
            } else {
                None
            },
            if status == "error" {
                Some(&final_err)
            } else if status == "cancelled" {
                Some("Cancelled by user")
            } else {
                None
            },
            Some(status),
            if total_tokens > 0 {
                Some(total_tokens)
            } else {
                None
            },
        );

        cleanup.completed = true;
        self.emit_subagent_update_to_parent(&parent_cid, &rid);
    }

    fn finish_cancelled_subagent(&self, rid: &str, parent_cid: &str) {
        self.db.subagent_run_update(
            rid,
            Some("cancelled"),
            None,
            Some("Cancelled by user"),
            Some("cancelled"),
            None,
        );
        lock_unpoison(&self.held_subagent_locks).remove(rid);
        lock_unpoison(&self.subagent_tasks).remove(rid);
        lock_unpoison(&self.subagent_cancels).remove(rid);
        self.emit_subagent_update_to_parent(parent_cid, rid);
    }

    pub async fn launch_subagent_batch(
        self: &Arc<Self>,
        parent_cid: &str,
        items: &[Value],
        max_parallel: usize,
    ) -> Result<Value, String> {
        let configured_max = self.subagents_max_parallel();
        if configured_max == 0
            || (!self.subagents_enabled() && !self.native_subagents_enabled())
        {
            return Err("Subagents are disabled in settings".to_string());
        }
        let eff_max = max_parallel.max(1).min(configured_max);
        let batch_id = Uuid::new_v4().simple().to_string()[..12].to_string();
        let active_now = self.db.subagent_active_count(Some(parent_cid));
        if active_now >= eff_max {
            return Err(format!(
                "Maximum of {eff_max} parallel subagent runs already active"
            ));
        }
        let mut runs = Vec::new();
        for item in items {
            let prompt = item["prompt"].as_str().unwrap_or("").trim();
            if prompt.is_empty() {
                continue;
            }
            let r = self.launch_subagent(
                parent_cid,
                prompt,
                item["title"].as_str().unwrap_or(""),
                &batch_id,
                item["role"].as_str().unwrap_or(""),
                item["model"].as_str().unwrap_or(""),
                item["workspace"].as_str().unwrap_or(""),
                item["read_only"].as_bool().unwrap_or(false),
            )?;
            runs.push(r);
        }
        Ok(json!({
            "batch_id": batch_id,
            "runs": runs,
            "stats": self.db.subagent_batch_stats(&batch_id),
        }))
    }

    pub fn cancel_subagent(&self, rid: &str) -> bool {
        let mut visited = std::collections::HashSet::new();
        self.cancel_subagent_visited(rid, &mut visited)
    }

    pub(super) fn cancel_subagent_visited(
        &self,
        rid: &str,
        visited: &mut std::collections::HashSet<String>,
    ) -> bool {
        if let Some((flag, n)) = lock_unpoison(&self.subagent_cancels).get(rid).cloned() {
            flag.store(true, Ordering::SeqCst);
            n.notify_waiters();
        }
        if let Some(handle) = lock_unpoison(&self.subagent_tasks).remove(rid) {
            handle.abort();
        }
        if let Some(run) = self.db.subagent_run_get(rid) {
            let parent_cid = run["parent_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_string();
            // Update status before recursing into the child turn so repeated/nested
            // lookups never see this run as active again.
            self.db.subagent_run_update(
                rid,
                Some("cancelled"),
                None,
                Some("Cancelled by user"),
                Some("cancelled"),
                None,
            );
            if let Some(cid) = run["child_conversation_id"].as_str() {
                self.cancel_turn_visited(cid, false, visited);
            }
            if !parent_cid.is_empty() {
                self.emit_subagent_update_to_parent(&parent_cid, rid);
            }
            return true;
        }
        false
    }

    pub fn steer_subagent(self: &Arc<Self>, rid: &str, text: &str) -> Result<Value, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Steering text is required".to_string());
        }
        let run = self
            .db
            .subagent_run_get(rid)
            .ok_or_else(|| "Subagent run not found".to_string())?;
        let status = run["status"].as_str().unwrap_or("");
        if !matches!(status, "queued" | "running") {
            return Err(format!("Subagent is not active (status: {status})"));
        }
        let cid = run["child_conversation_id"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if cid.is_empty() {
            return Err("Subagent has no conversation".to_string());
        }
        let updated_run = self
            .db
            .subagent_run_add_message(rid, "user", trimmed)
            .unwrap_or(run);
        let messages = self.db.subagent_run_messages(rid);
        let (delivered, queue_view): (bool, Vec<String>) = {
            let turns = lock_unpoison(&self.turns);
            let active_turn = turns.get(&cid).cloned();
            let mut qs = lock_unpoison(&self.queues);
            let q = qs.entry(cid.clone()).or_default();
            if q.len() < 16 {
                q.push_back((trimmed.to_string(), false));
            }
            let view = q.iter().map(|(p, _)| p.clone()).collect();
            let mut notified = false;
            if let Some(t) = active_turn {
                let mut g = lock_unpoison(&t);
                if !g.done && !g.cancelled {
                    g.interrupt_for_queue = true;
                    g.emit("queue_update", json!({"queue": view}));
                    if g.running_tools == 0 {
                        g.interrupted_for_queue = true;
                        g.cancel_notify.notify_waiters();
                    }
                    notified = true;
                }
            }
            (notified, view)
        };
        let _ = queue_view;
        Ok(json!({
            "ok": true,
            "queued": delivered,
            "run": updated_run,
            "messages": messages,
        }))
    }

    pub async fn retry_subagent(self: &Arc<Self>, rid: &str) -> Result<Value, String> {
        let run = self
            .db
            .subagent_run_get(rid)
            .ok_or_else(|| "Subagent run not found".to_string())?;
        if run["status"].as_str() == Some("running") {
            return Err("Subagent is still running".to_string());
        }
        self.launch_subagent(
            run["parent_conversation_id"].as_str().unwrap_or(""),
            run["prompt"].as_str().unwrap_or(""),
            run["title"].as_str().unwrap_or(""),
            run["batch_id"].as_str().unwrap_or(""),
            run["role"].as_str().unwrap_or(""),
            run["model"].as_str().unwrap_or(""),
            run["workspace"].as_str().unwrap_or(""),
            run["read_only"].as_bool().unwrap_or(false),
        )
    }

    pub fn cancel_batch(&self, batch_id: &str) -> usize {
        let runs = self.db.subagent_runs_list(None, 200, batch_id);
        let mut count = 0;
        for r in runs {
            if matches!(r["status"].as_str(), Some("queued" | "running")) {
                if let Some(id) = r["id"].as_str() {
                    if self.cancel_subagent(id) {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    pub async fn retry_failed_batch(self: &Arc<Self>, batch_id: &str) -> Vec<Value> {
        let runs = self.db.subagent_runs_list(None, 200, batch_id);
        let mut launched = Vec::new();
        for r in runs {
            if matches!(r["status"].as_str(), Some("error" | "cancelled")) {
                if let Some(id) = r["id"].as_str() {
                    if let Ok(new_run) = self.retry_subagent(id).await {
                        launched.push(new_run);
                    }
                }
            }
        }
        launched
    }
}
