use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::spec::{compute_levels, interpolate, parse_deps};
use crate::agent::AgentManager;
use crate::db::Database;
use crate::push::send_push;
use crate::util::now_ts;

fn step_timeout() -> Duration {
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

fn finish_workflow(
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

async fn run_levels(mgr: &Arc<AgentManager>, db: &Arc<Database>, wf_id: &str, notify_parent: bool) {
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

        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
        let mut handles = Vec::new();
        for i in &pending {
            let mgr_c = mgr.clone();
            let db_c = db.clone();
            let wid_c = wf_id.to_string();
            let idx = *i;
            let sem_c = sem.clone();
            handles.push(tokio::spawn(async move {
                let Ok(_permit) = sem_c.acquire_owned().await else {
                    return false;
                };
                run_step(&mgr_c, &db_c, &wid_c, idx).await
            }));
        }

        let mut level_failed = false;
        for h in handles {
            match h.await {
                Ok(true) => {}
                Ok(false) | Err(_) => level_failed = true,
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

async fn run_step(mgr: &Arc<AgentManager>, db: &Arc<Database>, wf_id: &str, idx: usize) -> bool {
    let steps = db.workflow_steps_list(wf_id);
    let Some(s) = steps.get(idx).cloned() else {
        return false;
    };
    let step_no = s["step_no"].as_i64().unwrap_or((idx + 1) as i64);
    let step_id = s["id"].as_str().unwrap_or("").to_string();
    let parent_cid = db
        .workflow_get(wf_id)
        .and_then(|w| w["parent_conversation_id"].as_str().map(str::to_string))
        .unwrap_or_default();

    let dep_set: HashSet<i64> = parse_deps(&s).into_iter().map(|d| d as i64).collect();
    let mut best_prev: Option<(String, String, f64, i64)> = None;
    for st in &steps {
        let st_no = st["step_no"].as_i64().unwrap_or(0);
        if st["status"].as_str() == Some("done")
            && st["id"].as_str() != Some(&step_id)
            && (dep_set.is_empty() || dep_set.contains(&st_no))
        {
            let fin = st["finished_at"].as_f64().unwrap_or(0.0);
            let is_newer = match &best_prev {
                None => true,
                Some((_, _, best_fin, best_no)) => fin
                    .total_cmp(best_fin)
                    .then_with(|| st_no.cmp(best_no))
                    .is_gt(),
            };
            if is_newer {
                best_prev = Some((
                    st["id"].as_str().unwrap_or("").to_string(),
                    st["result"].as_str().unwrap_or("").to_string(),
                    fin,
                    st_no,
                ));
            }
        }
    }
    let mut prev_results = HashMap::new();
    if let Some((id, res, fin, _)) = best_prev {
        prev_results.insert(id, (res, fin));
    }
    let prompt = interpolate(s["prompt"].as_str().unwrap_or(""), &prev_results);
    let attempts = 1 + s["max_retries"].as_i64().unwrap_or(0).clamp(0, 3);
    let mut last_err = String::new();

    for attempt in 1..=attempts {
        if mgr.is_workflow_cancelled(wf_id) {
            db.workflow_step_update(
                wf_id,
                step_no,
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
            db.workflow_update(wf_id, Some("cancelled"), None, None);
            return false;
        }
        db.workflow_step_update(
            wf_id,
            step_no,
            Some("running"),
            None,
            None,
            None,
            None,
            Some(attempt),
            None,
            None,
            Some(&format!("attempt {attempt}/{attempts} started")),
        );

        let outcome = exec_step(mgr, db, wf_id, &s, &prompt, &parent_cid).await;
        if outcome["status"].as_str() == Some("done") {
            let res_str: String = outcome["result"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(20_000)
                .collect();
            let rid = outcome["run_id"].as_str().unwrap_or("");
            let tokens = outcome["tokens"].as_i64().unwrap_or(0).max(0) as u64;
            db.workflow_step_update(
                wf_id,
                step_no,
                Some("done"),
                Some(&res_str),
                None,
                Some(rid),
                None,
                None,
                Some(tokens),
                None,
                Some("done"),
            );
            return true;
        }
        if outcome["status"].as_str() == Some("cancelled") || mgr.is_workflow_cancelled(wf_id) {
            db.workflow_step_update(
                wf_id,
                step_no,
                Some("cancelled"),
                None,
                Some("Workflow cancelled"),
                None,
                None,
                Some(attempt),
                None,
                None,
                Some("cancelled"),
            );
            db.workflow_update(wf_id, Some("cancelled"), None, None);
            return false;
        }
        last_err = outcome["error"]
            .as_str()
            .unwrap_or("step failed")
            .to_string();
        let short_err: String = last_err.chars().take(200).collect();
        db.workflow_step_update(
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
            Some(&format!("attempt {attempt} failed: {short_err}")),
        );
    }

    let err_clip: String = last_err.chars().take(4000).collect();
    db.workflow_step_update(
        wf_id,
        step_no,
        Some("error"),
        None,
        Some(&err_clip),
        None,
        None,
        Some(attempts),
        None,
        None,
        None,
    );
    false
}

async fn exec_step(
    mgr: &Arc<AgentManager>,
    db: &Arc<Database>,
    wf_id: &str,
    s: &Value,
    prompt: &str,
    parent_cid: &str,
) -> Value {
    let exec_mode = s["exec_mode"]
        .as_str()
        .or_else(|| s["exec"].as_str())
        .unwrap_or("auto");
    let use_sub_flag = s["use_subagent"]
        .as_bool()
        .or_else(|| s["use_subagent"].as_i64().map(|n| n != 0))
        .unwrap_or(false);
    let mut use_sub = (use_sub_flag || exec_mode == "subagent") && exec_mode != "direct";
    let read_only_flag = s["read_only"]
        .as_bool()
        .or_else(|| s["read_only"].as_i64().map(|n| n != 0))
        .unwrap_or(false);
    let step_no = s["step_no"].as_i64().unwrap_or(1);
    if use_sub && !mgr.subagents_enabled() {
        db.workflow_step_update(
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
            Some("subagents disabled — running directly instead"),
        );
        use_sub = false;
    }

    if read_only_flag && !use_sub {
        return json!({
            "status": "error",
            "error": "read_only workflow step requires subagent execution"
        });
    }

    if use_sub {
        match mgr.launch_subagent(
            parent_cid,
            prompt,
            s["title"].as_str().unwrap_or(""),
            wf_id,
            s["role"].as_str().unwrap_or(""),
            s["model"].as_str().unwrap_or(""),
            s["workspace"].as_str().unwrap_or(""),
            read_only_flag,
        ) {
            Ok(run) => {
                let rid = run["id"].as_str().unwrap_or("").to_string();
                db.workflow_step_update(
                    wf_id,
                    step_no,
                    None,
                    None,
                    None,
                    Some(&rid),
                    None,
                    None,
                    None,
                    None,
                    None,
                );
                let deadline = tokio::time::Instant::now() + step_timeout();
                loop {
                    if mgr.is_workflow_cancelled(wf_id) {
                        mgr.cancel_subagent(&rid);
                        return json!({"status": "cancelled", "error": "Workflow cancelled while subagent ran"});
                    }
                    if tokio::time::Instant::now() >= deadline {
                        mgr.cancel_subagent(&rid);
                        return json!({"status": "error", "error": "Workflow step timed out while waiting for subagent"});
                    }
                    let Some(cur) = db.subagent_run_get(&rid) else {
                        return json!({"status": "error", "error": "Subagent run vanished"});
                    };
                    match cur["status"].as_str().unwrap_or("") {
                        "done" => {
                            return json!({
                                "status": "done",
                                "result": cur["result"].as_str().unwrap_or(""),
                                "run_id": rid,
                                "tokens": cur["tokens"].as_i64().unwrap_or(0),
                            });
                        }
                        st @ ("error" | "cancelled") => {
                            return json!({
                                "status": st,
                                "error": cur["error"].as_str().filter(|x| !x.is_empty()).unwrap_or(st),
                                "run_id": rid,
                            });
                        }
                        _ => tokio::time::sleep(Duration::from_millis(250)).await,
                    }
                }
            }
            Err(e) => return json!({"status": "error", "error": e}),
        }
    }

    let conv_spec = s["conversation"].as_str().unwrap_or("self");
    let cid = if conv_spec == "self" {
        parent_cid.to_string()
    } else if let Some(target_conv) = db.get_conversation(conv_spec) {
        let target_id = target_conv["id"].as_str().unwrap_or("").to_string();
        if target_id != parent_cid {
            let Some(parent_conv) = db.get_conversation(parent_cid) else {
                return json!({
                    "status": "error",
                    "error": "Parent conversation not found; cannot verify target conversation privileges"
                });
            };
            let p_owner = parent_conv["owner_username"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let t_owner = target_conv["owner_username"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let p_is_root = !p_owner.is_empty() && db.is_user_root(&p_owner);
            if !p_is_root && (p_owner.is_empty() || t_owner != p_owner) {
                return json!({
                    "status": "error",
                    "error": format!(
                        "Target conversation '{conv_spec}' is not owned by the parent conversation owner"
                    )
                });
            }
            let p_allow_all = parent_conv["allow_all_tools"].as_bool().unwrap_or(false);
            let p_allow_outside = parent_conv["allow_outside_reads"]
                .as_bool()
                .unwrap_or(false);
            let p_skip_review = !parent_conv["review_file_edits"].as_bool().unwrap_or(true);
            let t_allow_all = target_conv["allow_all_tools"].as_bool().unwrap_or(true);
            let t_allow_outside = target_conv["allow_outside_reads"].as_bool().unwrap_or(true);
            let t_skip_review = !target_conv["review_file_edits"].as_bool().unwrap_or(false);
            let def_ws = crate::config::get_default_workspace();
            let p_ws_raw = parent_conv["workspace"].as_str().unwrap_or("").trim();
            let t_ws_raw = target_conv["workspace"].as_str().unwrap_or("").trim();
            let p_ws = if p_ws_raw.is_empty() {
                def_ws.as_str()
            } else {
                p_ws_raw
            };
            let t_ws = if t_ws_raw.is_empty() {
                def_ws.as_str()
            } else {
                t_ws_raw
            };
            let p_mcps: std::collections::BTreeSet<&str> = parent_conv["mcp_servers"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let t_mcps: std::collections::BTreeSet<&str> = target_conv["mcp_servers"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let extra_mcp = t_mcps.iter().any(|m| !p_mcps.contains(m));
            if (t_allow_all && !p_allow_all)
                || (t_allow_outside && !p_allow_outside)
                || (t_skip_review && !p_skip_review)
                || extra_mcp
                || t_ws != p_ws
            {
                return json!({
                    "status": "error",
                    "error": format!(
                        "Target conversation '{conv_spec}' has broader privileges than the parent conversation"
                    )
                });
            }
        }
        target_id
    } else {
        return json!({"status": "error", "error": format!("Conversation '{conv_spec}' not found")});
    };

    if mgr.is_running(&cid) {
        return json!({"status": "error", "error": format!("Conversation {cid} is already running a turn")});
    }
    db.workflow_step_update(
        wf_id,
        step_no,
        None,
        None,
        None,
        None,
        Some(&cid),
        None,
        None,
        None,
        None,
    );
    let pre_msgs = db.get_messages(&cid);
    let pre_last_id = pre_msgs
        .last()
        .and_then(|m| m["id"].as_str().map(String::from));
    let pre_last_ts = pre_msgs
        .last()
        .and_then(|m| m["created_at"].as_f64())
        .unwrap_or(0.0);
    let (queued, handle) = mgr.start_or_queue(&cid, prompt);
    if queued {
        return json!({"status": "error", "error": "Conversation turn was queued instead of started (race)"});
    }
    if let Some(mut h) = handle {
        let deadline = tokio::time::Instant::now() + step_timeout();
        loop {
            if mgr.is_workflow_cancelled(wf_id) {
                mgr.cancel_turn(&cid);
                let _ = tokio::time::timeout(Duration::from_secs(10), &mut h).await;
                return json!({"status": "cancelled", "error": "Workflow cancelled while step ran"});
            }
            if tokio::time::Instant::now() >= deadline {
                mgr.cancel_turn(&cid);
                let _ = tokio::time::timeout(Duration::from_secs(10), &mut h).await;
                return json!({"status": "error", "error": "Workflow step timed out"});
            }
            tokio::select! {
                _ = &mut h => break,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }

    let msgs = db.get_messages(&cid);
    let mut saw_assistant = false;
    let mut last_text = String::new();
    let mut last_err = String::new();
    for m in msgs.iter().rev() {
        if let Some(ref pid) = pre_last_id {
            if m["id"].as_str() == Some(pid.as_str()) {
                break;
            }
        }
        if m["created_at"].as_f64().unwrap_or(0.0) < pre_last_ts {
            break;
        }
        if m["role"].as_str() != Some("assistant") {
            continue;
        }
        saw_assistant = true;
        if m["status"].as_str() == Some("cancelled") {
            return json!({"status": "cancelled", "error": "Conversation turn was cancelled"});
        }
        if m["status"].as_str() == Some("error") {
            let e_txt: String = m["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(4000)
                .collect();
            last_err = if e_txt.is_empty() {
                "Assistant turn failed with an error".to_string()
            } else {
                e_txt
            };
        } else if last_text.is_empty() {
            last_text = m["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(20_000)
                .collect();
        }
        if !last_text.is_empty() || !last_err.is_empty() {
            break;
        }
    }
    if !last_err.is_empty() && last_text.is_empty() {
        json!({"status": "error", "error": last_err})
    } else if !saw_assistant {
        json!({"status": "error", "error": "No assistant response produced for workflow step"})
    } else {
        json!({"status": "done", "result": if last_text.is_empty() { "(empty result)" } else { &last_text }, "tokens": 0})
    }
}

fn notify_parent_final(client: &reqwest::Client, db: &Arc<Database>, wf_id: &str) {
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
