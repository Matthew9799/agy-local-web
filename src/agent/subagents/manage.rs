//! Subagent management: finish_cancelled_subagent, batches, cancel, steer, retry. Split 1:1 from `subagents.rs` (v5.22.0).

use std::sync::atomic::Ordering;

use std::sync::Arc;

use serde_json::{json, Value};

use uuid::Uuid;

use crate::util::lock_unpoison;

use super::super::AgentManager;

impl AgentManager {
    pub(in crate::agent) fn finish_cancelled_subagent(&self, rid: &str, parent_cid: &str) {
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
        if configured_max == 0 || (!self.subagents_enabled() && !self.native_subagents_enabled()) {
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
            if active_now + runs.len() >= eff_max {
                break;
            }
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

    pub(in crate::agent) fn cancel_subagent_visited(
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
