//! Autonomous subagent lifecycle, batch orchestration, steering, and cancellation.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

use crate::config::{get_default_workspace, load_config_cached};
use crate::strata::get_full_status_cached;
use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::live_turn::LiveTurn;
use super::AgentManager;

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
        if !self.subagents_enabled() {
            return Err("Subagents are disabled in settings".to_string());
        }
        let parent = self
            .db
            .get_conversation(parent_cid)
            .ok_or_else(|| "Parent conversation not found".to_string())?;
        let ws = if !workspace.is_empty() {
            workspace.to_string()
        } else {
            parent["workspace"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(get_default_workspace)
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
                true,
                true,
                false,
                &[],
                "medium",
            )
            .map_err(|e| e.to_string())?;
        let child_cid = child_conv["id"].as_str().unwrap_or("").to_string();
        let run = self
            .db
            .subagent_run_create(
                parent_cid,
                &eff_title,
                prompt,
                &child_cid,
                batch_id,
                role,
                model,
                &ws,
                "subagent",
            )
            .map_err(|e| e.to_string())?;
        let rid = run["id"].as_str().unwrap_or("").to_string();

        let notify = Arc::new(Notify::new());
        lock_unpoison(&self.subagent_cancels).insert(rid.clone(), notify.clone());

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
                notify,
            )
            .await;
        });
        lock_unpoison(&self.subagent_tasks).insert(rid.clone(), handle);

        Ok(self.db.subagent_run_get(&rid).unwrap_or_else(|| json!({"id": rid})))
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
        notify: Arc<Notify>,
    ) {
        let cfg = load_config_cached(&self.db);
        let single_slot = get_full_status_cached(&self.http, &cfg)
            .await
            .get("concurrency_serving")
            .and_then(|v| v.as_i64())
            == Some(1);

        let _slot_guard = if single_slot {
            lock_unpoison(&self.held_subagent_locks).insert(rid.clone());
            Some(self.single_slot_subagent_lock.lock().await)
        } else {
            None
        };

        self.db
            .subagent_run_update(&rid, Some("running"), None, None, Some("running"), None);

        let gen = {
            let mut gens = lock_unpoison(&self.turn_gens);
            let n = gens.get(&child_cid).copied().unwrap_or(0) + 1;
            gens.insert(child_cid.clone(), n);
            n
        };
        let turn = Arc::new(Mutex::new(LiveTurn::new(&child_cid, gen, &prompt, false)));
        lock_unpoison(&self.turns).insert(child_cid.clone(), turn.clone());
        let inserted_turn = turn.clone();

        let turn_cancel = lock_unpoison(&turn).cancel_notify.clone();
        let relay = tokio::spawn(async move {
            notify.notified().await;
            turn_cancel.notify_waiters();
        });

        Box::pin(self.execute_single_turn(
            &child_cid,
            &turn,
            &prompt,
            false,
            if model.is_empty() { None } else { Some(model.as_str()) },
            read_only,
            &role,
            &rid,
        ))
        .await;
        relay.abort();

        let (cancelled, out_text) = {
            let g = lock_unpoison(&turn);
            (g.cancelled, g.content.clone())
        };
        let status = if cancelled {
            "cancelled"
        } else if out_text.starts_with("Error:") {
            "error"
        } else {
            "done"
        };
        self.db.subagent_run_update(
            &rid,
            Some(status),
            if status == "done" { Some(&out_text) } else { None },
            if status == "error" { Some(&out_text) } else { None },
            Some(status),
            None,
        );

        lock_unpoison(&self.held_subagent_locks).remove(&rid);
        lock_unpoison(&self.subagent_tasks).remove(&rid);
        lock_unpoison(&self.subagent_cancels).remove(&rid);

        if let Some(parent_turn) = lock_unpoison(&self.turns).get(&parent_cid).cloned() {
            if let Some(run) = self.db.subagent_run_get(&rid) {
                lock_unpoison(&parent_turn).emit("subagent_update", json!({"run": run}));
            }
        }
        {
            let mut turns = lock_unpoison(&self.turns);
            if turns.get(&child_cid).map(|t| Arc::ptr_eq(t, &inserted_turn)).unwrap_or(false) {
                turns.remove(&child_cid);
            }
        }
    }

    pub async fn launch_subagent_batch(
        self: &Arc<Self>,
        parent_cid: &str,
        items: &[Value],
        max_parallel: usize,
    ) -> Result<Value, String> {
        if !self.subagents_enabled() {
            return Err("Subagents are disabled in settings".to_string());
        }
        let batch_id = Uuid::new_v4().simple().to_string()[..12].to_string();
        let sem = Arc::new(Semaphore::new(max_parallel.max(1)));
        let mut runs = Vec::new();
        for item in items {
            let prompt = item["prompt"].as_str().unwrap_or("").trim();
            if prompt.is_empty() {
                continue;
            }
            let _p = sem.acquire().await.ok();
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
        if let Some(n) = lock_unpoison(&self.subagent_cancels).get(rid).cloned() {
            n.notify_waiters();
        }
        if let Some(run) = self.db.subagent_run_get(rid) {
            if let Some(cid) = run["child_conversation_id"].as_str() {
                self.cancel_turn(cid);
            }
            self.db.subagent_run_update(
                rid,
                Some("cancelled"),
                None,
                Some("Cancelled by user"),
                Some("cancelled"),
                None,
            );
            return true;
        }
        false
    }

    pub fn steer_subagent(self: &Arc<Self>, rid: &str, text: &str) -> Result<Value, String> {
        let run = self
            .db
            .subagent_run_get(rid)
            .ok_or_else(|| "Subagent run not found".to_string())?;
        let cid = run["child_conversation_id"].as_str().unwrap_or("");
        if cid.is_empty() {
            return Err("Subagent has no conversation".to_string());
        }
        let (queued, _) = self.start_or_queue(cid, text);
        Ok(json!({"ok": true, "queued": queued, "run": run}))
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
