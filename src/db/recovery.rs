use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::{now_ts, Database};

impl Database {
    pub fn recover_orphaned_state(&self) -> Value {
        let now = now_ts();
        let mut interrupted: Vec<Value> = Vec::new();
        let mut settled_plans: Vec<String> = Vec::new();
        let (c_sub, c_sched, c_sruns, c_msg, c_wf_steps, c_wf);
        let committed;
        {
            let mut conn = self.conn();
            let tx_res = conn.transaction();
            if let Ok(tx) = tx_res {
                let mut streaming_rows = Vec::new();
                if let Ok(mut stmt) = tx.prepare(
                    "SELECT id, conversation_id, content, created_at FROM messages WHERE status = 'streaming' ORDER BY created_at DESC, rowid DESC",
                ) {
                    if let Ok(iter) = stmt.query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, f64>(3)?,
                        ))
                    }) {
                        for row in iter.flatten() {
                            streaming_rows.push(row);
                        }
                    }
                }
                let mut seen = std::collections::HashSet::new();
                for (mid, cid, content, cts) in streaming_rows {
                    if let Err(e) = self.settle_message_steps_segment(&tx, &mid) {
                        tracing::warn!("failed settling message steps segment {mid}: {e}");
                    }
                    if !seen.insert(cid.clone()) {
                        continue;
                    }
                    let user_prompt: String = tx
                        .query_row(
                            "SELECT content FROM messages WHERE conversation_id = ?1 AND role = 'user' AND created_at <= ?2 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                            params![cid, cts],
                            |r| r.get(0),
                        )
                        .unwrap_or_default();
                    let partial = content.trim().chars().take(4000).collect::<String>();
                    if let Ok(rows) = self.plan_steps_get_inner(&tx, &cid) {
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
                                        json!({"title": s["title"].as_str().unwrap_or(""), "status": "failed"})
                                    } else {
                                        s.clone()
                                    }
                                })
                                .collect();
                            let _ = tx.execute(
                                "INSERT INTO plan_steps (conversation_id, steps_json, updated_at) VALUES (?1, ?2, ?3)
                                 ON CONFLICT(conversation_id) DO UPDATE SET steps_json = excluded.steps_json, updated_at = excluded.updated_at",
                                params![
                                    cid,
                                    serde_json::to_string(&settled).unwrap_or_else(|_| "[]".to_string()),
                                    now
                                ],
                            );
                            settled_plans.push(cid.clone());
                        }
                    }
                    interrupted.push(json!({
                        "conversation_id": cid,
                        "message_id": mid,
                        "user_prompt": user_prompt.chars().take(4000).collect::<String>(),
                        "partial_content": partial,
                    }));
                }
                c_sub = tx
                    .execute(
                        "UPDATE subagent_runs SET status = 'error', error = 'Interrupted by server restart', finished_at = ?1 WHERE status IN ('running', 'queued')",
                        params![now],
                    )
                    .unwrap_or(0);
                c_sched = tx
                    .execute(
                        "UPDATE schedules SET last_status = 'interrupted' WHERE last_status = 'running'",
                        [],
                    )
                    .unwrap_or(0);
                c_sruns = tx
                    .execute(
                        "UPDATE schedule_runs SET status = 'interrupted', finished_at = ?1 WHERE status = 'running'",
                        params![now],
                    )
                    .unwrap_or(0);
                c_msg = tx
                    .execute(
                        "UPDATE messages SET status = 'error' WHERE status = 'streaming'",
                        [],
                    )
                    .unwrap_or(0);
                c_wf_steps = tx
                    .execute(
                        "UPDATE workflow_steps SET status = 'error', error = 'Interrupted by server restart', finished_at = ?1 WHERE status = 'running'",
                        params![now],
                    )
                    .unwrap_or(0);
                c_wf = tx
                    .execute(
                        "UPDATE workflows SET status = 'error', finished_at = ?1 WHERE status = 'running'",
                        params![now],
                    )
                    .unwrap_or(0);
                committed = match tx.commit() {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::error!(error = %e, "failed to commit orphaned state recovery transaction");
                        false
                    }
                };
            } else {
                c_sub = 0;
                c_sched = 0;
                c_sruns = 0;
                c_msg = 0;
                c_wf_steps = 0;
                c_wf = 0;
                committed = false;
            }
        }
        if !committed {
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

    fn plan_steps_get_inner(&self, conn: &Connection, cid: &str) -> rusqlite::Result<Vec<Value>> {
        let mut stmt =
            conn.prepare("SELECT steps_json FROM plan_steps WHERE conversation_id = ?1")?;
        let raw: String = stmt
            .query_row(params![cid], |r| r.get::<_, String>(0))
            .unwrap_or_else(|_| "[]".to_string());
        Ok(serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default())
    }

    fn settle_message_steps_segment(&self, conn: &Connection, mid: &str) -> rusqlite::Result<()> {
        let raw: String = conn.query_row(
            "SELECT segments_json FROM messages WHERE id = ?1",
            params![mid],
            |r| r.get::<_, String>(0),
        )?;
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
            conn.execute(
                "UPDATE messages SET segments_json = ?1 WHERE id = ?2",
                params![
                    serde_json::to_string(&segs).unwrap_or_else(|_| "[]".to_string()),
                    mid
                ],
            )?;
        }
        Ok(())
    }
}
