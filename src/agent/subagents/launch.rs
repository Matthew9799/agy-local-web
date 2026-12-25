//! Subagent settings and launch: enabled toggles, launch_subagent, stage updates. Split 1:1 from `subagents.rs` (v5.22.0).

use std::sync::atomic::AtomicBool;

use std::sync::Arc;

use serde_json::{json, Value};

use tokio::sync::Notify;

use crate::config::get_default_workspace;

use crate::tools::truncate_chars;

use crate::util::lock_unpoison;

use super::super::AgentManager;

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
            .get_setting(super::super::prompt::MANDATORY_NOTES_SETTING_KEY)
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
        self.launch_subagent_with_max_steps(
            parent_cid, prompt, title, batch_id, role, model, workspace, read_only, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn launch_subagent_with_max_steps(
        self: &Arc<Self>,
        parent_cid: &str,
        prompt: &str,
        title: &str,
        batch_id: &str,
        role: &str,
        model: &str,
        workspace: &str,
        read_only: bool,
        max_steps: Option<u32>,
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
        // Preserve parent MCP list for read-only subagents too: request assembly
        // and schemas filter to read-only MCP tools (web_search, Serena, etc.).
        let child_mcps: &[String] = &parent_mcps;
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
                max_steps,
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

    pub(in crate::agent) fn emit_subagent_update_to_parent(&self, parent_cid: &str, rid: &str) {
        if let Some(parent_turn) = lock_unpoison(&self.turns).get(parent_cid).cloned() {
            if let Some(run) = self.db.subagent_run_get(rid) {
                lock_unpoison(&parent_turn).emit("subagent_update", json!({"run": run}));
            }
        }
    }

    pub(in crate::agent) fn update_subagent_stage(&self, rid: &str, stage: &str) {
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
}
