//! Workflow execution state flags, event emission, steering, retry, cancellation, and template launch.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::util::{lock_unpoison, now_ts};

use super::AgentManager;

impl AgentManager {
    pub fn mark_workflow_running(&self, wf_id: &str) -> bool {
        let mut g = lock_unpoison(&self.workflows_running);
        if g.contains(wf_id) {
            return false;
        }
        lock_unpoison(&self.workflows_cancelled).remove(wf_id);
        g.insert(wf_id.to_string());
        true
    }

    pub fn unmark_workflow_running(&self, wf_id: &str) {
        lock_unpoison(&self.workflows_running).remove(wf_id);
    }

    pub fn is_workflow_running(&self, wf_id: &str) -> bool {
        lock_unpoison(&self.workflows_running).contains(wf_id)
    }

    pub fn is_workflow_cancelled(&self, wf_id: &str) -> bool {
        lock_unpoison(&self.workflows_cancelled).contains(wf_id)
    }

    pub fn emit_workflow_event(&self, parent_cid: &str, payload: Value) {
        if parent_cid.is_empty() {
            return;
        }
        if let Some(t) = lock_unpoison(&self.turns).get(parent_cid).cloned() {
            let mut g = lock_unpoison(&t);
            if !g.done {
                g.emit("workflow_update", payload);
            }
        }
    }

    pub async fn steer_workflow_step(
        self: &Arc<Self>,
        wf_id: &str,
        step_no: i64,
        text: &str,
    ) -> Result<Value, String> {
        let st = self
            .db
            .workflow_step_get(wf_id, step_no)
            .ok_or_else(|| format!("Step {step_no} not found"))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Steer text is required".to_string());
        }
        let rid = st["run_id"].as_str().unwrap_or("");
        if !rid.is_empty() {
            if let Some(run) = self.db.subagent_run_get(rid) {
                if run["status"].as_str() == Some("running") {
                    self.steer_subagent(rid, trimmed)?;
                    let clip: String = trimmed.chars().take(2000).collect();
                    self.db.workflow_step_update(
                        wf_id,
                        step_no,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(&clip),
                    );
                    return Ok(self
                        .db
                        .workflow_step_get(wf_id, step_no)
                        .unwrap_or_else(|| json!({})));
                }
            }
        }
        let cid = st["child_conversation_id"].as_str().unwrap_or("");
        if !cid.is_empty() && self.queue_if_running(cid, trimmed) {
            let clip: String = trimmed.chars().take(2000).collect();
            self.db.workflow_step_update(
                wf_id,
                step_no,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&clip),
            );
            return Ok(self
                .db
                .workflow_step_get(wf_id, step_no)
                .unwrap_or_else(|| json!({})));
        }
        Err("Step is not running (nothing to steer)".to_string())
    }

    pub async fn retry_workflow_step(
        self: &Arc<Self>,
        wf_id: &str,
        step_no: i64,
    ) -> Result<Value, String> {
        if !self.mark_workflow_running(wf_id) {
            return Err("Workflow is currently running".to_string());
        }
        let st = match self.db.workflow_step_get(wf_id, step_no) {
            Some(s) => s,
            None => {
                self.unmark_workflow_running(wf_id);
                return Err(format!("Step {step_no} not found"));
            }
        };
        if st["status"].as_str() == Some("running") {
            self.unmark_workflow_running(wf_id);
            return Err("Step is still running".to_string());
        }
        self.db.workflow_step_update(
            wf_id,
            step_no,
            Some("pending"),
            Some(""),
            Some(""),
            None,
            None,
            Some(0),
            None,
            None,
            None,
        );
        let mut spawned = false;
        if let Some(wf) = self.db.workflow_get(wf_id) {
            if matches!(wf["status"].as_str(), Some("done" | "error" | "cancelled")) {
                for ds in self.db.workflow_steps_list(wf_id) {
                    if ds["status"].as_str() == Some("skipped") {
                        if let Some(dno) = ds["step_no"].as_i64() {
                            self.db.workflow_step_update(
                                wf_id,
                                dno,
                                Some("pending"),
                                Some(""),
                                Some(""),
                                None,
                                None,
                                Some(0),
                                None,
                                None,
                                None,
                            );
                        }
                    }
                }
                self.db.workflow_update(wf_id, Some("running"), None, None);
                self.unmark_workflow_running(wf_id);
                spawned = true;
                let mgr_c = self.clone();
                let db_c = self.db.clone();
                let wid_c = wf_id.to_string();
                tokio::spawn(async move {
                    crate::workflows::run_workflow(mgr_c, db_c, wid_c, true).await;
                });
            }
        }
        if !spawned {
            self.unmark_workflow_running(wf_id);
        }
        Ok(self
            .db
            .workflow_step_get(wf_id, step_no)
            .unwrap_or_else(|| json!({})))
    }

    pub async fn cancel_workflow(&self, wf_id: &str) -> Value {
        lock_unpoison(&self.workflows_cancelled).insert(wf_id.to_string());
        self.db
            .workflow_update(wf_id, Some("cancelled"), None, Some(now_ts()));
        let parent_cid = self
            .db
            .workflow_get(wf_id)
            .and_then(|w| w["parent_conversation_id"].as_str().map(String::from))
            .unwrap_or_default();
        for s in self.db.workflow_steps_list(wf_id) {
            if matches!(s["status"].as_str(), Some("pending" | "running")) {
                if let Some(no) = s["step_no"].as_i64() {
                    self.db.workflow_step_update(
                        wf_id,
                        no,
                        Some("cancelled"),
                        None,
                        Some("Workflow cancelled"),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                }
                if let Some(rid) = s["run_id"].as_str() {
                    if !rid.is_empty() {
                        self.cancel_subagent(rid);
                    }
                }
                if let Some(child_cid) = s["child_conversation_id"].as_str() {
                    if !child_cid.is_empty() && child_cid != parent_cid {
                        self.cancel_turn(child_cid);
                    }
                }
            }
        }
        let wf_opt = self.db.workflow_get(wf_id);
        if let Some(ref wf) = wf_opt {
            if let Some(pcid) = wf["parent_conversation_id"].as_str() {
                self.emit_workflow_event(pcid, json!({"workflow": wf}));
            }
        }
        json!({"workflow": wf_opt})
    }

    pub async fn launch_workflow_template(
        self: &Arc<Self>,
        tid: &str,
        cid: &str,
    ) -> Result<Value, String> {
        let tpl = self
            .db
            .wf_template_get(tid)
            .ok_or_else(|| "Template not found".to_string())?;
        let steps_raw = tpl["steps"].as_array().cloned().unwrap_or_default();
        let normalized = crate::workflows::normalize_spec(&steps_raw)?;
        let title = tpl["name"].as_str().unwrap_or("Workflow");
        let wf = self
            .db
            .workflow_create(cid, title, &normalized)
            .map_err(|e| e.to_string())?;
        let wid = wf["id"].as_str().unwrap_or("").to_string();
        let mgr_c = self.clone();
        let db_c = self.db.clone();
        let wid_c = wid.clone();
        tokio::spawn(async move {
            crate::workflows::run_workflow(mgr_c, db_c, wid_c, true).await;
        });
        Ok(json!({
            "workflow": self.db.workflow_get(&wid),
            "steps": self.db.workflow_steps_list(&wid),
        }))
    }
}
