use anyhow::anyhow;
use serde_json::{json, Value};

use super::{now_ts, Database};

fn settle_message_steps_segment(
    tx: &mut postgres::Transaction<'_>,
    mid: &str,
) -> anyhow::Result<()> {
    let Some(row) = tx
        .query_opt("SELECT segments_json FROM messages WHERE id = $1", &[&mid])
        .map_err(|e| anyhow!("{e}"))?
    else {
        return Ok(());
    };
    let raw: String = row.try_get(0).unwrap_or_default();
    let Ok(Value::Array(mut segs)) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    let mut changed = false;
    for seg in segs.iter_mut() {
        if seg.get("type").and_then(|v| v.as_str()) == Some("steps") {
            if let Some(rows) = seg.get_mut("steps").and_then(|v| v.as_array_mut()) {
                for row in rows.iter_mut() {
                    let st = row
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pending");
                    if !crate::tools::is_complete_step_status(st) {
                        row["status"] = json!("failed");
                        changed = true;
                    }
                }
            }
        }
    }
    if changed {
        let updated = serde_json::to_string(&segs).unwrap_or_else(|_| "[]".to_string());
        tx.execute(
            "UPDATE messages SET segments_json = $1 WHERE id = $2",
            &[&updated, &mid],
        )
        .map_err(|e| anyhow!("{e}"))?;
    }
    Ok(())
}

impl Database {
    pub fn recover_orphaned_state(&self) -> Value {
        let now = now_ts();
        let outcome = self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let streaming_rows: Vec<(String, String, String, f64)> = tx
                .query(
                    "SELECT id, conversation_id, content, created_at FROM messages WHERE status = 'streaming' ORDER BY created_at DESC, seq DESC",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?
                .into_iter()
                .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
                .collect();

            let mut interrupted: Vec<Value> = Vec::new();
            let mut settled_plans: Vec<String> = Vec::new();
            let mut seen = std::collections::HashSet::new();

            for (mid, cid, content, cts) in streaming_rows {
                settle_message_steps_segment(&mut tx, &mid)?;
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let user_prompt: String = tx
                    .query_opt(
                        "SELECT content FROM messages WHERE conversation_id = $1 AND role = 'user' AND created_at <= $2 ORDER BY created_at DESC, seq DESC LIMIT 1",
                        &[&cid, &cts],
                    )
                    .map_err(|e| anyhow!("{e}"))?
                    .and_then(|r| r.try_get(0).ok())
                    .unwrap_or_default();
                let partial: String = content.trim().chars().take(4000).collect();

                if let Some(ps_row) = tx
                    .query_opt(
                        "SELECT steps_json FROM plan_steps WHERE conversation_id = $1",
                        &[&cid],
                    )
                    .map_err(|e| anyhow!("{e}"))?
                {
                    let raw: String = ps_row.try_get(0).unwrap_or_else(|_| "[]".to_string());
                    if let Some(rows) = serde_json::from_str::<Value>(&raw)
                        .ok()
                        .and_then(|v| v.as_array().cloned())
                    {
                        if !rows.is_empty()
                            && rows.iter().any(|s| {
                                !crate::tools::is_complete_step_status(
                                    s["status"].as_str().unwrap_or(""),
                                )
                            })
                        {
                            let settled: Vec<Value> = rows
                                .iter()
                                .map(|s| {
                                    let st = s["status"].as_str().unwrap_or("pending");
                                    if !crate::tools::is_complete_step_status(st) {
                                        let mut updated = s.clone();
                                        if let Some(obj) = updated.as_object_mut() {
                                            obj.insert("status".to_string(), json!("failed"));
                                        }
                                        updated
                                    } else {
                                        s.clone()
                                    }
                                })
                                .collect();
                            let payload =
                                serde_json::to_string(&settled).unwrap_or_else(|_| "[]".to_string());
                            tx.execute(
                                "INSERT INTO plan_steps (conversation_id, steps_json, updated_at)
                                 VALUES ($1, $2, $3)
                                 ON CONFLICT (conversation_id) DO UPDATE SET steps_json = EXCLUDED.steps_json, updated_at = EXCLUDED.updated_at",
                                &[&cid, &payload, &now],
                            )
                            .map_err(|e| anyhow!("{e}"))?;
                            settled_plans.push(cid.clone());
                        }
                    }
                }
                interrupted.push(json!({
                    "conversation_id": cid,
                    "message_id": mid,
                    "user_prompt": user_prompt.chars().take(4000).collect::<String>(),
                    "partial_content": partial,
                }));
            }

            let c_sub = tx
                .execute(
                    "UPDATE subagent_runs SET status = 'error', error = 'Interrupted by server restart', finished_at = $1 WHERE status IN ('running', 'queued')",
                    &[&now],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let c_sched = tx
                .execute(
                    "UPDATE schedules SET last_status = 'interrupted' WHERE last_status = 'running'",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let c_sruns = tx
                .execute(
                    "UPDATE schedule_runs SET status = 'interrupted', finished_at = $1 WHERE status = 'running'",
                    &[&now],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let c_msg = tx
                .execute(
                    "UPDATE messages SET status = 'error' WHERE status = 'streaming'",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let c_wf_steps = tx
                .execute(
                    "UPDATE workflow_steps SET status = 'error', error = 'Interrupted by server restart', finished_at = $1 WHERE status = 'running'",
                    &[&now],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let c_wf = tx
                .execute(
                    "UPDATE workflows SET status = 'error', finished_at = $1 WHERE status = 'running'",
                    &[&now],
                )
                .map_err(|e| anyhow!("{e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok((c_sub, c_sched, c_sruns, c_msg, c_wf_steps, c_wf, settled_plans, interrupted))
        });

        let (c_sub, c_sched, c_sruns, c_msg, c_wf_steps, c_wf, settled_plans, interrupted) =
            match outcome {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "recover_orphaned_state transaction failed");
                    return json!({
                        "subagent_runs": 0,
                        "schedules": 0,
                        "schedule_runs": 0,
                        "messages": 0,
                        "workflow_steps": 0,
                        "workflows": 0,
                        "settled_plans": [],
                        "interrupted_conversations": [],
                    });
                }
            };

        for item in &interrupted {
            if let Some(cid) = item["conversation_id"].as_str() {
                let up: String = item["user_prompt"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(800)
                    .collect();
                let pt: String = item["partial_content"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(1200)
                    .collect();
                let existing = self
                    .agent_note_get(cid)
                    .and_then(|v| v["note"].as_str().map(String::from))
                    .unwrap_or_default();
                let mut cp = format!(
                    "[Auto-Resume Checkpoint] Previous turn was interrupted by a server restart.\nInterrupted request: {}\n",
                    up
                );
                if !pt.is_empty() {
                    cp.push_str(&format!("Partial output before restart:\n{}\n", pt));
                }
                if settled_plans.iter().any(|c| c == cid) {
                    cp.push_str(
                        "Task-card note: the previous turn's plan card was auto-settled (open rows marked failed) \n\
                         because the restart froze it mid-flight. Verify the ACTUAL state of each stage and repair \n\
                         the card with `update_steps` (done for verified-complete work, failed/skipped for what \n\
                         truly did not finish) before continuing.\n",
                    );
                }
                let merged = if existing.trim().is_empty() {
                    cp.trim().to_string()
                } else {
                    format!("{}\n\n{}", existing.trim(), cp.trim())
                };
                let _ = self.agent_note_set(cid, &merged);
            }
        }

        json!({
            "subagent_runs": c_sub,
            "schedules": c_sched,
            "schedule_runs": c_sruns,
            "messages": c_msg,
            "workflow_steps": c_wf_steps,
            "workflows": c_wf,
            "settled_plans": settled_plans,
            "interrupted_conversations": interrupted,
        })
    }
}
