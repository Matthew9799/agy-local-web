//! Workflow entry, level orchestration, and finish handling. Split 1:1 from `runner.rs` (v5.22.0).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::super::spec::{compute_levels, parse_deps};
use crate::agent::AgentManager;
use crate::db::Database;
use crate::util::now_ts;

use super::notify::notify_parent_final;
use super::steps::run_step;

pub(super) fn step_timeout() -> Duration {
    let secs = std::env::var("AGY_WORKFLOW_STEP_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1800)
        .clamp(10, 86_400);
    Duration::from_secs(secs)
}

struct WorkflowRunningGuard {
    mgr: Arc<AgentManager>,
    wf_id: String,
}

impl Drop for WorkflowRunningGuard {
    fn drop(&mut self) {
        self.mgr.unmark_workflow_running(&self.wf_id);
    }
}

pub async fn run_workflow(
    mgr: Arc<AgentManager>,
    db: Arc<Database>,
    wf_id: String,
    notify_parent: bool,
) {
    let Some(wf) = db.workflow_get(&wf_id) else {
        return;
    };
    let status = wf["status"].as_str().unwrap_or("");
    if matches!(status, "done" | "error" | "cancelled") {
        return;
    }
    if !mgr.mark_workflow_running(&wf_id) {
        return;
    }
    let _guard = WorkflowRunningGuard {
        mgr: mgr.clone(),
        wf_id: wf_id.clone(),
    };

    run_levels(&mgr, &db, &wf_id, notify_parent).await;
}

pub(super) fn finish_workflow(
    mgr: &Arc<AgentManager>,
    db: &Arc<Database>,
    wf_id: &str,
    parent_cid: &str,
    final_status: &str,
    notify_parent: bool,
) {
    db.workflow_update(wf_id, Some(final_status), None, Some(now_ts()));
    if let Some(wf) = db.workflow_get(wf_id) {
        mgr.emit_workflow_event(parent_cid, json!({"workflow": wf}));
    }
    if notify_parent && !parent_cid.is_empty() {
        notify_parent_final(&mgr.http, db, wf_id);
    }
}

pub(super) async fn run_levels(
    mgr: &Arc<AgentManager>,
    db: &Arc<Database>,
    wf_id: &str,
    notify_parent: bool,
) {
    let steps = db.workflow_steps_list(wf_id);
    let parent_cid = db
        .workflow_get(wf_id)
        .and_then(|w| w["parent_conversation_id"].as_str().map(str::to_string))
        .unwrap_or_default();
    let levels = compute_levels(&steps);

    for lvl in levels {
        if mgr.is_workflow_cancelled(wf_id) {
            return;
        }
        let steps_now = db.workflow_steps_list(wf_id);
        let mut pending = Vec::new();
        for i in lvl {
            let Some(step_row) = steps_now.get(i) else {
                continue;
            };
            let st = step_row["status"].as_str().unwrap_or("");
            if matches!(st, "done" | "skipped" | "error" | "cancelled") {
                continue;
            }
            let deps = parse_deps(step_row);
            let bad = deps.into_iter().any(|d| {
                steps_now
                    .iter()
                    .find(|sr| sr["step_no"].as_i64() == Some(d as i64))
                    .is_some_and(|sr| {
                        matches!(
                            sr["status"].as_str().unwrap_or(""),
                            "error" | "cancelled" | "skipped"
                        )
                    })
            });
            if bad {
                let step_no = step_row["step_no"].as_i64().unwrap_or((i + 1) as i64);
                db.workflow_step_update(
                    wf_id,
                    step_no,
                    Some("skipped"),
                    None,
                    Some("Upstream step failed or was skipped"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                );
            } else {
                pending.push(i);
            }
        }
        if pending.is_empty() {
            continue;
        }

        // Partition pending steps: serialize direct-mode steps targeting the same conversation
        // to prevent concurrent self-conversation races, while still fanning out subagents and
        // distinct target conversations in parallel (capped at 4).
        let mut parallel_idxs = Vec::new();
        let mut serial_by_conv: HashMap<String, Vec<usize>> = HashMap::new();
        for &i in &pending {
            let Some(srow) = steps_now.get(i) else {
                continue;
            };
            let exec_mode = srow["exec_mode"]
                .as_str()
                .or_else(|| srow["exec"].as_str())
                .unwrap_or("auto");
            let use_sub_flag = srow["use_subagent"]
                .as_bool()
                .or_else(|| srow["use_subagent"].as_i64().map(|n| n != 0))
                .unwrap_or(false);
            let will_use_sub = (use_sub_flag || exec_mode == "subagent")
                && exec_mode != "direct"
                && mgr.subagents_enabled();
            if will_use_sub {
                parallel_idxs.push(i);
            } else {
                let conv_spec = srow["conversation"].as_str().unwrap_or("self");
                let target_key = if conv_spec == "self" {
                    parent_cid.clone()
                } else {
                    conv_spec.to_string()
                };
                serial_by_conv.entry(target_key).or_default().push(i);
            }
        }

        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
        let mut handles = Vec::new();
        for idx in parallel_idxs {
            let mgr_c = mgr.clone();
            let db_c = db.clone();
            let wid_c = wf_id.to_string();
            let sem_c = sem.clone();
            handles.push(tokio::spawn(async move {
                let Ok(_permit) = sem_c.acquire_owned().await else {
                    return false;
                };
                run_step(&mgr_c, &db_c, &wid_c, idx).await
            }));
        }
        for (_target_conv, group) in serial_by_conv {
            let mgr_c = mgr.clone();
            let db_c = db.clone();
            let wid_c = wf_id.to_string();
            let sem_c = sem.clone();
            handles.push(tokio::spawn(async move {
                let Ok(_permit) = sem_c.acquire_owned().await else {
                    return false;
                };
                let mut all_ok = true;
                for idx in group {
                    if !run_step(&mgr_c, &db_c, &wid_c, idx).await {
                        all_ok = false;
                        if mgr_c.is_workflow_cancelled(&wid_c) {
                            break;
                        }
                        let on_err = db_c
                            .workflow_steps_list(&wid_c)
                            .get(idx)
                            .and_then(|sr| sr["on_error"].as_str().map(str::to_string))
                            .unwrap_or_else(|| "stop".to_string());
                        if on_err != "continue" {
                            break;
                        }
                    }
                }
                all_ok
            }));
        }

        let mut level_failed = false;
        for h in handles {
            match h.await {
                Ok(true) => {}
                Ok(false) => level_failed = true,
                Err(e) => {
                    tracing::warn!(workflow_id = %wf_id, error = %e, "workflow step task failed");
                    level_failed = true;
                }
            }
        }

        if level_failed {
            let fresh = db.workflow_steps_list(wf_id);
            let mut by_no: HashMap<i64, Value> = fresh
                .iter()
                .map(|s| (s["step_no"].as_i64().unwrap_or(0), s.clone()))
                .collect();
            for i in &pending {
                let Some(srow) = steps_now.get(*i) else {
                    continue;
                };
                let no = srow["step_no"].as_i64().unwrap_or((*i + 1) as i64);
                if by_no.get(&no).and_then(|s| s["status"].as_str()) == Some("running") {
                    if let Some(rid) = by_no
                        .get(&no)
                        .and_then(|s| s["run_id"].as_str())
                        .filter(|s| !s.is_empty())
                    {
                        mgr.cancel_subagent(rid);
                    }
                    db.workflow_step_update(
                        wf_id,
                        no,
                        Some("error"),
                        None,
                        Some("Level aborted"),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                    if let Some(s) = db.workflow_step_get(wf_id, no) {
                        by_no.insert(no, s);
                    }
                }
            }

            let failed_requires_stop = pending.iter().any(|i| {
                steps_now.get(*i).is_some_and(|srow| {
                    let no = srow["step_no"].as_i64().unwrap_or((*i + 1) as i64);
                    by_no.get(&no).is_some_and(|s| {
                        s["status"].as_str() == Some("error")
                            && s["on_error"].as_str().unwrap_or("stop") != "continue"
                    })
                })
            });

            if failed_requires_stop {
                for (no, s) in &by_no {
                    if s["status"].as_str() == Some("pending") {
                        db.workflow_step_update(
                            wf_id,
                            *no,
                            Some("skipped"),
                            None,
                            Some("Aborted by failed step"),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        );
                    }
                }
                finish_workflow(mgr, db, wf_id, &parent_cid, "error", notify_parent);
                return;
            }
        }
    }

    if mgr.is_workflow_cancelled(wf_id) {
        return;
    }
    finish_workflow(mgr, db, wf_id, &parent_cid, "done", notify_parent);
}
