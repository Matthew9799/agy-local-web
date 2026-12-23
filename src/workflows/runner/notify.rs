//! Parent notification and workflow resume. Split 1:1 from `runner.rs` (v5.22.0).

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::json;

use crate::agent::AgentManager;
use crate::db::Database;
use crate::push::send_push;

use super::levels::run_workflow;

pub(super) fn notify_parent_final(client: &reqwest::Client, db: &Arc<Database>, wf_id: &str) {
    let wf = db.workflow_get(wf_id).unwrap_or_else(|| json!({}));
    let steps = db.workflow_steps_list(wf_id);
    let done = steps
        .iter()
        .filter(|s| s["status"].as_str() == Some("done"))
        .count();
    let failed = steps
        .iter()
        .filter(|s| matches!(s["status"].as_str(), Some("error" | "cancelled")))
        .count();
    let title = wf["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(wf_id);
    let mut summary = format!("Workflow '{title}': {done}/{} steps done", steps.len());
    if failed > 0 {
        summary.push_str(&format!(", {failed} failed"));
    }
    let cid = wf["parent_conversation_id"].as_str().unwrap_or("");
    let db_c = db.clone();
    let client_c = client.clone();
    let url = format!("/?cid={cid}");
    let tag = format!("workflow-{wf_id}");
    tokio::spawn(async move {
        let _ = send_push(
            &db_c,
            &client_c,
            "Workflow finished — Antigravity",
            &summary.chars().take(160).collect::<String>(),
            &url,
            &tag,
            "",
        )
        .await;
    });
}

pub async fn resume_workflows(mgr: Arc<AgentManager>, db: Arc<Database>) -> usize {
    let wfs = db.workflows_list(None, 100, "running");
    let mut resumed = 0usize;
    let mut seen = HashSet::new();
    for wf in wfs {
        let wid = wf["id"].as_str().unwrap_or("").to_string();
        if wid.is_empty() || !seen.insert(wid.clone()) {
            continue;
        }
        for s in db.workflow_steps_list(&wid) {
            if s["status"].as_str() == Some("running") {
                if let Some(no) = s["step_no"].as_i64() {
                    db.workflow_step_update(
                        &wid,
                        no,
                        Some("pending"),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                }
            }
        }
        let mgr_c = mgr.clone();
        let db_c = db.clone();
        tokio::spawn(async move {
            run_workflow(mgr_c, db_c, wid, true).await;
        });
        resumed += 1;
    }
    resumed
}
