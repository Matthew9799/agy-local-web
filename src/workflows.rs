//! Deterministic DAG multi-step workflows on SQLite + subagents/conversations.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Value};

use crate::agent::AgentManager;
use crate::db::Database;
use crate::push::send_push;

pub const MAX_STEPS: usize = 16;
pub const MAX_PROMPT_LEN: usize = 16_000;
pub const MAX_TITLE_LEN: usize = 120;

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn norm_on_error(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("stop").trim().to_ascii_lowercase().as_str() {
        "continue" => "continue",
        "retry_step" => "retry_step",
        _ => "stop",
    }
}

fn norm_exec(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
        "subagent" => "subagent",
        "direct" => "direct",
        _ => "auto",
    }
}

pub fn normalize_spec(steps: &[Value]) -> Result<Vec<Value>, String> {
    if steps.is_empty() {
        return Err("A workflow needs at least one step".to_string());
    }
    if steps.len() > MAX_STEPS {
        return Err(format!("A workflow may have at most {MAX_STEPS} steps"));
    }
    let mut out = Vec::with_capacity(steps.len());
    for (i, raw) in steps.iter().enumerate() {
        let Some(obj) = raw.as_object() else {
            return Err(format!("Step {}: must be an object", i + 1));
        };
        let prompt = obj
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if prompt.is_empty() {
            return Err(format!("Step {}: prompt is required", i + 1));
        }
        if prompt.len() > MAX_PROMPT_LEN {
            return Err(format!("Step {}: prompt exceeds {MAX_PROMPT_LEN} chars", i + 1));
        }
        let deps_val = obj.get("depends_on").cloned().unwrap_or_else(|| json!([]));
        let Some(deps_arr) = deps_val.as_array() else {
            return Err(format!("Step {}: depends_on must be a list of 1-based step numbers", i + 1));
        };
        let mut deps = Vec::new();
        for d in deps_arr {
            let Some(n) = d.as_i64() else {
                return Err(format!("Step {}: depends_on must be a list of 1-based step numbers", i + 1));
            };
            if n < 1 {
                return Err(format!("Step {}: depends_on must be a list of 1-based step numbers", i + 1));
            }
            deps.push(n);
        }
        deps.sort_unstable();
        deps.dedup();

        let title_raw = obj.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        let title: String = if title_raw.is_empty() {
            format!("Step {}", i + 1)
        } else {
            title_raw.chars().take(MAX_TITLE_LEN).collect()
        };
        let level = obj.get("level").and_then(|v| v.as_i64()).unwrap_or(0).max(0);
        let conversation = obj
            .get("conversation")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("self")
            .to_string();
        let role: String = obj
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(60)
            .collect();
        let model: String = obj
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect();
        let workspace: String = obj
            .get("workspace")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(300)
            .collect();
        let read_only = obj.get("read_only").and_then(|v| v.as_bool()).unwrap_or(false);
        let use_subagent = obj
            .get("use_subagent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let exec = norm_exec(obj.get("exec").and_then(|v| v.as_str()));
        let on_error = norm_on_error(obj.get("on_error").and_then(|v| v.as_str()));
        let max_retries = obj
            .get("max_retries")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .clamp(0, 3);

        out.push(json!({
            "title": title,
            "prompt": prompt,
            "level": level,
            "depends_on": deps,
            "conversation": conversation,
            "role": role,
            "model": model,
            "workspace": workspace,
            "read_only": read_only,
            "use_subagent": use_subagent,
            "exec": exec,
            "on_error": on_error,
            "max_retries": max_retries,
        }));
    }

    let n = out.len() as i64;
    for (i, s) in out.iter().enumerate() {
        for d in s["depends_on"].as_array().unwrap() {
            let dn = d.as_i64().unwrap();
            if dn > n {
                return Err(format!(
                    "Step {}: depends_on references step {dn} (only {n} steps)",
                    i + 1
                ));
            }
            if dn == (i as i64 + 1) {
                return Err(format!("Step {}: cannot depend on itself", i + 1));
            }
        }
    }

    // Cycle detection (DFS).
    let mut state = vec![0u8; out.len()];
    fn visit(
        idx: usize,
        out: &[Value],
        state: &mut [u8],
        stack: &mut Vec<usize>,
    ) -> Result<(), String> {
        if state[idx] == 2 {
            return Ok(());
        }
        if state[idx] == 1 {
            let pos = stack.iter().position(|&x| x == idx).unwrap_or(0);
            let mut cycle: Vec<String> = stack[pos..].iter().map(|x| (x + 1).to_string()).collect();
            cycle.push((idx + 1).to_string());
            return Err(format!(
                "Workflow has a dependency cycle: {}",
                cycle.join(" -> ")
            ));
        }
        state[idx] = 1;
        stack.push(idx);
        for d in out[idx]["depends_on"].as_array().unwrap() {
            let dep_idx = (d.as_i64().unwrap() - 1) as usize;
            visit(dep_idx, out, state, stack)?;
        }
        stack.pop();
        state[idx] = 2;
        Ok(())
    }
    for i in 0..out.len() {
        let mut stack = Vec::new();
        visit(i, &out, &mut state, &mut stack)?;
    }

    Ok(out)
}

pub fn parse_deps(s: &Value) -> Vec<usize> {
    if let Some(arr) = s.get("depends_on").and_then(|v| v.as_array()) {
        return arr
            .iter()
            .filter_map(|v| v.as_i64())
            .filter(|&n| n >= 1)
            .map(|n| n as usize)
            .collect();
    }
    if let Some(raw) = s.get("depends_on_json").and_then(|v| v.as_str()) {
        if let Ok(arr) = serde_json::from_str::<Vec<i64>>(raw) {
            return arr
                .into_iter()
                .filter(|&n| n >= 1)
                .map(|n| n as usize)
                .collect();
        }
    }
    Vec::new()
}

pub fn compute_levels(steps: &[Value]) -> Vec<Vec<usize>> {
    let n = steps.len();
    if n == 0 {
        return Vec::new();
    }
    let mut eff = vec![0i64; n];
    for i in 0..n {
        let deps = parse_deps(&steps[i]);
        let hint = steps[i].get("level").and_then(|v| v.as_i64()).unwrap_or(0);
        let max_dep = deps
            .into_iter()
            .filter(|&d| d >= 1 && d <= n)
            .map(|d| eff[d - 1])
            .max()
            .unwrap_or(-1);
        eff[i] = hint.max(max_dep + 1);
    }
    let max_lvl = *eff.iter().max().unwrap_or(&-1);
    let mut out = Vec::new();
    for lvl in 0..=max_lvl {
        let idxs: Vec<usize> = (0..n).filter(|&i| eff[i] == lvl).collect();
        if !idxs.is_empty() {
            out.push(idxs);
        }
    }
    out
}

pub fn interpolate(prompt: &str, results: &HashMap<String, (String, f64)>) -> String {
    if !prompt.contains("{{prev") {
        return prompt.to_string();
    }
    let text = results
        .values()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|v| v.0.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("(no result)");
    let r1 = Regex::new(r"\{\{\s*prev\s*\}\}").unwrap();
    let r2 = Regex::new(r"\{\{\s*prev_result\s*\}\}").unwrap();
    let out = r1.replace_all(prompt, text);
    r2.replace_all(&out, text).into_owned()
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

    run_levels(&mgr, &db, &wf_id, notify_parent).await;
    mgr.unmark_workflow_running(&wf_id);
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
            let st = steps_now[i]["status"].as_str().unwrap_or("");
            if matches!(st, "done" | "skipped") {
                continue;
            }
            let deps = parse_deps(&steps_now[i]);
            let bad = deps.into_iter().any(|d| {
                d >= 1
                    && d <= steps_now.len()
                    && matches!(
                        steps_now[d - 1]["status"].as_str().unwrap_or(""),
                        "error" | "cancelled" | "skipped"
                    )
            });
            if bad {
                let step_no = steps_now[i]["step_no"].as_i64().unwrap_or((i + 1) as i64);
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

        let mut handles = Vec::new();
        for i in &pending {
            let mgr_c = mgr.clone();
            let db_c = db.clone();
            let wid_c = wf_id.to_string();
            let idx = *i;
            handles.push(tokio::spawn(async move {
                run_step(&mgr_c, &db_c, &wid_c, idx).await
            }));
        }

        let mut level_failed = false;
        for h in handles {
            match h.await {
                Ok(true) => {}
                Ok(false) => level_failed = true,
                Err(_) => level_failed = true,
            }
        }

        if level_failed {
            let fresh = db.workflow_steps_list(wf_id);
            let mut by_no: HashMap<i64, Value> = fresh
                .iter()
                .map(|s| (s["step_no"].as_i64().unwrap_or(0), s.clone()))
                .collect();
            for i in &pending {
                let no = steps_now[*i]["step_no"].as_i64().unwrap_or((*i + 1) as i64);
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
            let remaining: Vec<i64> = by_no
                .iter()
                .filter(|(_, s)| matches!(s["status"].as_str(), Some("pending" | "skipped")))
                .map(|(&no, _)| no)
                .collect();
            let stop_anyway = remaining.iter().any(|no| {
                by_no.get(no).and_then(|s| s["on_error"].as_str()).unwrap_or("stop") == "stop"
            });
            for (no, s) in &by_no {
                if s["status"].as_str() == Some("pending")
                    && (stop_anyway || s["on_error"].as_str().unwrap_or("stop") == "stop")
                {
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
            let final_st = if stop_anyway { "error" } else { "done" };
            db.workflow_update(wf_id, Some(final_st), None, Some(now_ts()));
            if let Some(wf) = db.workflow_get(wf_id) {
                mgr.emit_workflow_event(&parent_cid, json!({"workflow": wf}));
            }
            if notify_parent && !parent_cid.is_empty() {
                notify_parent_final(&mgr.http, db, wf_id);
            }
            return;
        }
    }

    db.workflow_update(wf_id, Some("done"), None, Some(now_ts()));
    if let Some(wf) = db.workflow_get(wf_id) {
        mgr.emit_workflow_event(&parent_cid, json!({"workflow": wf}));
    }
    if notify_parent && !parent_cid.is_empty() {
        notify_parent_final(&mgr.http, db, wf_id);
    }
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

    let mut prev_results = HashMap::new();
    for st in &steps {
        if st["status"].as_str() == Some("done") && st["id"].as_str() != Some(&step_id) {
            prev_results.insert(
                st["id"].as_str().unwrap_or("").to_string(),
                (
                    st["result"].as_str().unwrap_or("").to_string(),
                    st["finished_at"].as_f64().unwrap_or(0.0),
                ),
            );
        }
    }
    let prompt = interpolate(s["prompt"].as_str().unwrap_or(""), &prev_results);
    let attempts = 1 + s["max_retries"].as_i64().unwrap_or(0);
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
            let tokens = outcome["tokens"].as_i64().unwrap_or(0);
            db.workflow_step_update(
                wf_id,
                step_no,
                Some("done"),
                Some(&res_str),
                None,
                Some(rid),
                None,
                None,
                Some(tokens as u64),
                None,
                Some("done"),
            );
            return true;
        }
        last_err = outcome["error"].as_str().unwrap_or("step failed").to_string();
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
    let mut use_sub = s["use_subagent"].as_bool().unwrap_or(false) && exec_mode != "direct";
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

    if use_sub {
        match mgr.launch_subagent(
            parent_cid,
            prompt,
            s["title"].as_str().unwrap_or(""),
            wf_id,
            s["role"].as_str().unwrap_or(""),
            s["model"].as_str().unwrap_or(""),
            s["workspace"].as_str().unwrap_or(""),
            s["read_only"].as_bool().unwrap_or(false),
        ) {
            Ok(run) => {
                let rid = run["id"].as_str().unwrap_or("").to_string();
                loop {
                    if mgr.is_workflow_cancelled(wf_id) {
                        return json!({"status": "error", "error": "Workflow cancelled while subagent ran"});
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
                                "status": "error",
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
    } else if let Some(c) = db.get_conversation(conv_spec) {
        c["id"].as_str().unwrap_or("").to_string()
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
    let (queued, handle) = mgr.start_or_queue(&cid, prompt);
    if queued {
        return json!({"status": "error", "error": "Conversation turn was queued instead of started (race)"});
    }
    if let Some(h) = handle {
        let _ = h.await;
    }

    let msgs = db.get_messages(&cid);
    let mut last_text = String::new();
    let mut last_err = String::new();
    for m in msgs.iter().rev() {
        if m["role"].as_str() != Some("assistant") {
            continue;
        }
        if m["status"].as_str() == Some("error") {
            last_err = m["content"].as_str().unwrap_or("").chars().take(4000).collect();
        } else if last_text.is_empty() {
            last_text = m["content"].as_str().unwrap_or("").chars().take(20_000).collect();
        }
        if !last_text.is_empty() || !last_err.is_empty() {
            break;
        }
    }
    if !last_err.is_empty() && last_text.is_empty() {
        json!({"status": "error", "error": last_err})
    } else {
        json!({"status": "done", "result": if last_text.is_empty() { "(empty result)" } else { &last_text }, "tokens": 0})
    }
}

fn notify_parent_final(client: &reqwest::Client, db: &Arc<Database>, wf_id: &str) {
    let wf = db.workflow_get(wf_id).unwrap_or_else(|| json!({}));
    let steps = db.workflow_steps_list(wf_id);
    let done = steps.iter().filter(|s| s["status"].as_str() == Some("done")).count();
    let failed = steps
        .iter()
        .filter(|s| matches!(s["status"].as_str(), Some("error" | "cancelled")))
        .count();
    let title = wf["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(wf_id);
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
                    db.workflow_step_update(&wid, no, Some("pending"), None, None, None, None, None, None, None, None);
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
