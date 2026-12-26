use anyhow::{anyhow, Result};
use postgres::types::ToSql;
use serde_json::{json, Value};

use super::row_map::{
    row_to_object, row_to_wf_template, row_to_workflow_step, PgUpdateBuilder, PgVal,
};
use super::{hex10, hex12, now_ts, Database};

impl Database {
    pub fn workflow_create(&self, parent_cid: &str, title: &str, steps: &[Value]) -> Result<Value> {
        let wid = hex10();
        let now = now_ts();
        let spec_json = serde_json::to_string(steps)?;
        let p_cid = parent_cid.to_string();
        let title_s: String = title.trim().chars().take(120).collect();
        let steps_owned = steps.to_vec();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let wf_row = tx
                .query_one(
                    "INSERT INTO workflows (id, parent_conversation_id, title, spec_json, status, created_at)
                     VALUES ($1, $2, $3, $4, 'running', $5) RETURNING *",
                    &[&wid, &p_cid, &title_s, &spec_json, &now],
                )
                .map_err(|e| anyhow!("pg workflow_create: {e}"))?;
            for (i, s) in steps_owned.iter().enumerate() {
                let sid = hex12();
                let step_no = (i + 1) as i64;
                let stitle: String = s["title"].as_str().unwrap_or("").chars().take(120).collect();
                let sprompt = s["prompt"].as_str().unwrap_or("").to_string();
                let level = s["level"].as_i64().unwrap_or(0);
                let deps_json = if s["depends_on"].is_array() {
                    serde_json::to_string(&s["depends_on"]).unwrap_or_else(|_| "[]".to_string())
                } else {
                    "[]".to_string()
                };
                let use_sub = s["use_subagent"]
                    .as_bool()
                    .or_else(|| s["use_subagent"].as_i64().map(|n| n != 0))
                    .unwrap_or(false) as i64;
                let exec_mode = s["exec"]
                    .as_str()
                    .or_else(|| s["exec_mode"].as_str())
                    .unwrap_or("auto")
                    .to_string();
                let on_err = s["on_error"].as_str().unwrap_or("stop").to_string();
                let max_retries = s["max_retries"].as_i64().unwrap_or(0);
                let role: String = s["role"].as_str().unwrap_or("").chars().take(60).collect();
                let model: String = s["model"].as_str().unwrap_or("").chars().take(120).collect();
                let workspace: String = s["workspace"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(300)
                    .collect();
                let read_only = s["read_only"]
                    .as_bool()
                    .or_else(|| s["read_only"].as_i64().map(|n| n != 0))
                    .unwrap_or(false) as i64;
                let conversation: String = s["conversation"]
                    .as_str()
                    .unwrap_or("self")
                    .chars()
                    .take(40)
                    .collect();
                tx.execute(
                    "INSERT INTO workflow_steps (id, workflow_id, step_no, title, prompt, status, level, depends_on_json, use_subagent, exec_mode, on_error, max_retries, role, model, workspace, read_only, conversation)
                     VALUES ($1,$2,$3,$4,$5,'pending',$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
                    &[
                        &sid, &wid, &step_no, &stitle, &sprompt, &level, &deps_json, &use_sub,
                        &exec_mode, &on_err, &max_retries, &role, &model, &workspace, &read_only,
                        &conversation,
                    ],
                )
                .map_err(|e| anyhow!("pg workflow_step insert: {e}"))?;
            }
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(row_to_object(&wf_row))
        })
    }

    pub fn workflow_get(&self, wid: &str) -> Option<Value> {
        let wid_s = wid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM workflows WHERE id = $1", &[&wid_s])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_object(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn workflow_update(
        &self,
        wid: &str,
        status: Option<&str>,
        title: Option<&str>,
        finished_at: Option<f64>,
    ) -> Option<Value> {
        let mut builder = PgUpdateBuilder::new();
        if let Some(s) = status {
            builder.push_str("status", s);
        }
        if let Some(t) = title {
            builder.push_str("title", t);
        }
        if let Some(f) = finished_at {
            builder.push_real("finished_at", f);
        }
        if builder.is_empty() {
            return self.workflow_get(wid);
        }
        let wid_s = wid.to_string();
        let wid_sel = wid.to_string();
        self.with_client(move |c| {
            builder
                .execute(c, "workflows", "id = {p1}", [PgVal::Text(wid_s)])
                .map_err(|e| anyhow!("pg workflow_update: {e}"))?;
            let row = c
                .query_opt("SELECT * FROM workflows WHERE id = $1", &[&wid_sel])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_object(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn workflows_list(
        &self,
        parent_cid: Option<&str>,
        limit: usize,
        status: &str,
    ) -> Vec<Value> {
        let p_opt = parent_cid.filter(|s| !s.is_empty()).map(str::to_string);
        let st_s = status.to_string();
        let lim = limit as i64;
        self.with_client(move |c| {
            let mut clauses = Vec::new();
            let mut vals: Vec<Box<dyn ToSql + Sync>> = Vec::new();
            if let Some(ref p) = p_opt {
                vals.push(Box::new(p.clone()));
                clauses.push(format!("parent_conversation_id = ${}", vals.len()));
            }
            if !st_s.is_empty() {
                vals.push(Box::new(st_s.clone()));
                clauses.push(format!("status = ${}", vals.len()));
            }
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", clauses.join(" AND "))
            };
            vals.push(Box::new(lim));
            let sql = format!(
                "SELECT * FROM workflows{} ORDER BY created_at DESC LIMIT ${}",
                where_sql,
                vals.len()
            );
            let refs: Vec<&(dyn ToSql + Sync)> =
                vals.iter().map(|v| &**v as &(dyn ToSql + Sync)).collect();
            let rows = c.query(&sql, &refs).map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_object).collect())
        })
        .unwrap_or_default()
    }

    pub fn workflow_steps_list(&self, wid: &str) -> Vec<Value> {
        let wid_s = wid.to_string();
        self.with_client(move |c| {
            let rows = c
                .query(
                    "SELECT * FROM workflow_steps WHERE workflow_id = $1 ORDER BY step_no ASC",
                    &[&wid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_workflow_step).collect())
        })
        .unwrap_or_default()
    }

    pub fn workflow_step_get(&self, wid: &str, step_no: i64) -> Option<Value> {
        let wid_s = wid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt(
                    "SELECT * FROM workflow_steps WHERE workflow_id = $1 AND step_no = $2",
                    &[&wid_s, &step_no],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_workflow_step(&r)))
        })
        .ok()
        .flatten()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn workflow_step_update(
        &self,
        wid: &str,
        step_no: i64,
        status: Option<&str>,
        result: Option<&str>,
        error: Option<&str>,
        run_id: Option<&str>,
        child_cid: Option<&str>,
        attempt: Option<i64>,
        tokens: Option<u64>,
        steer_text: Option<&str>,
        log_append: Option<&str>,
    ) -> Option<Value> {
        let mut builder = PgUpdateBuilder::new();
        let now = now_ts();
        if let Some(st) = status {
            builder.push_str("status", st);
            if st == "running" {
                builder.push_coalesce_real("started_at", now);
                builder.push_null_real("finished_at");
            } else if st == "pending" {
                builder.push_null_real("finished_at");
            }
            if matches!(st, "done" | "error" | "cancelled" | "skipped") {
                builder.push_real("finished_at", now);
            }
        }
        if let Some(r) = result {
            builder.push_str("result", r.chars().take(20000).collect::<String>());
        }
        if let Some(e) = error {
            builder.push_str("error", e.chars().take(4000).collect::<String>());
        }
        if let Some(rid) = run_id {
            builder.push_str("run_id", rid);
        }
        if let Some(c) = child_cid {
            builder.push_str("child_conversation_id", c);
        }
        if let Some(a) = attempt {
            builder.push_i64("attempt", a);
        }
        if let Some(t) = tokens {
            builder.push_i64("tokens", t.min(i64::MAX as u64) as i64);
        }
        if let Some(s) = steer_text {
            builder.push_str("steer_text", s.chars().take(2000).collect::<String>());
        }
        let log_opt = log_append.map(str::to_string);
        let wid_s = wid.to_string();
        let wid_sel = wid.to_string();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            if let Some(la) = log_opt {
                let old: String = tx
                    .query_opt(
                        "SELECT log FROM workflow_steps WHERE workflow_id = $1 AND step_no = $2 FOR UPDATE",
                        &[&wid_s, &step_no],
                    )
                    .map_err(|e| anyhow!("{e}"))?
                    .and_then(|r| r.try_get(0).ok())
                    .unwrap_or_default();
                let merged = format!("{old}\n{la}").trim_matches('\n').to_string();
                let lines: Vec<&str> = merged.lines().collect();
                let tail = &lines[lines.len().saturating_sub(40)..];
                builder.push_str("log", tail.join("\n"));
            }
            if !builder.is_empty() {
                builder
                    .execute(
                        &mut tx,
                        "workflow_steps",
                        "workflow_id = {p1} AND step_no = {p2}",
                        [PgVal::Text(wid_s), PgVal::I64(step_no)],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
            }
            let row = tx
                .query_opt(
                    "SELECT * FROM workflow_steps WHERE workflow_id = $1 AND step_no = $2",
                    &[&wid_sel, &step_no],
                )
                .map_err(|e| anyhow!("{e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_workflow_step(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn workflow_delete(&self, wid: &str) -> bool {
        let wid_s = wid.to_string();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            tx.execute(
                "DELETE FROM workflow_steps WHERE workflow_id = $1",
                &[&wid_s],
            )
            .map_err(|e| anyhow!("{e}"))?;
            let deleted = tx
                .execute("DELETE FROM workflows WHERE id = $1", &[&wid_s])
                .map_err(|e| anyhow!("{e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(deleted > 0)
        })
        .unwrap_or(false)
    }

    pub fn workflow_stats(&self, wid: &str) -> Value {
        let steps = self.workflow_steps_list(wid);
        let total = steps.len();
        let done = steps
            .iter()
            .filter(|s| s["status"].as_str() == Some("done"))
            .count();
        let failed = steps
            .iter()
            .filter(|s| matches!(s["status"].as_str(), Some("error" | "cancelled")))
            .count();
        let running = steps
            .iter()
            .filter(|s| s["status"].as_str() == Some("running"))
            .count();
        let pending = steps
            .iter()
            .filter(|s| s["status"].as_str() == Some("pending"))
            .count();
        let skipped = steps
            .iter()
            .filter(|s| s["status"].as_str() == Some("skipped"))
            .count();
        let tokens: u64 = steps.iter().filter_map(|s| s["tokens"].as_u64()).sum();
        json!({
            "workflow_id": wid,
            "total": total,
            "done": done,
            "failed": failed,
            "running": running,
            "pending": pending,
            "skipped": skipped,
            "tokens": tokens,
            "finished": total > 0 && (done + failed + skipped) >= total,
        })
    }

    pub fn wf_template_create(&self, name: &str, steps: &[Value]) -> Result<Value> {
        let tid = hex10();
        let now = now_ts();
        let sj = serde_json::to_string(steps)?;
        let cname: String = name.trim().chars().take(120).collect();
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO workflow_templates (id, name, steps_json, created_at, updated_at)
                     VALUES ($1, $2, $3, $4, $5) RETURNING *",
                    &[&tid, &cname, &sj, &now, &now],
                )
                .map_err(|e| anyhow!("pg wf_template_create: {e}"))?;
            Ok(row_to_wf_template(&row))
        })
    }

    pub fn wf_template_get(&self, tid: &str) -> Option<Value> {
        let tid_s = tid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM workflow_templates WHERE id = $1", &[&tid_s])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_wf_template(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn wf_templates_list(&self, limit: usize) -> Vec<Value> {
        let lim = limit as i64;
        self.with_client(move |c| {
            let rows = c
                .query(
                    "SELECT * FROM workflow_templates ORDER BY updated_at DESC LIMIT $1",
                    &[&lim],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_wf_template).collect())
        })
        .unwrap_or_default()
    }

    pub fn wf_template_update(
        &self,
        tid: &str,
        name: Option<&str>,
        steps: Option<&[Value]>,
    ) -> Option<Value> {
        if name.is_none() && steps.is_none() {
            return self.wf_template_get(tid);
        }
        let mut builder = PgUpdateBuilder::new();
        builder.push_real("updated_at", now_ts());
        if let Some(n) = name {
            builder.push_str("name", n.trim().chars().take(120).collect::<String>());
        }
        if let Some(st) = steps {
            builder.push_str(
                "steps_json",
                serde_json::to_string(st).unwrap_or_else(|_| "[]".to_string()),
            );
        }
        let tid_s = tid.to_string();
        let tid_sel = tid.to_string();
        self.with_client(move |c| {
            builder
                .execute(c, "workflow_templates", "id = {p1}", [PgVal::Text(tid_s)])
                .map_err(|e| anyhow!("pg wf_template_update: {e}"))?;
            let row = c
                .query_opt(
                    "SELECT * FROM workflow_templates WHERE id = $1",
                    &[&tid_sel],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_wf_template(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn wf_template_delete(&self, tid: &str) -> bool {
        let tid_s = tid.to_string();
        self.with_client(move |c| {
            c.execute("DELETE FROM workflow_templates WHERE id = $1", &[&tid_s])
                .map_err(|e| anyhow!("{e}"))
        })
        .unwrap_or(0)
            > 0
    }
}
