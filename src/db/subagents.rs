use anyhow::{anyhow, Result};
use postgres::types::ToSql;
use serde_json::{json, Value};

use super::row_map::{row_to_object, row_to_subagent_run, PgUpdateBuilder, PgVal};
use super::{hex12, now_ts, Database};

impl Database {
    #[allow(clippy::too_many_arguments)]
    pub fn subagent_run_create(
        &self,
        parent_cid: &str,
        title: &str,
        prompt: &str,
        child_cid: &str,
        batch_id: &str,
        role: &str,
        model: &str,
        workspace: &str,
        source: &str,
    ) -> Result<Value> {
        let rid = hex12();
        let now = now_ts();
        let p_cid = parent_cid.to_string();
        let c_cid = child_cid.to_string();
        let title_s: String = title.trim().chars().take(120).collect();
        let prompt_s = prompt.to_string();
        let bid = batch_id.to_string();
        let role_s: String = role.chars().take(60).collect();
        let model_s: String = model.chars().take(120).collect();
        let ws_s: String = workspace.chars().take(300).collect();
        let src_s: String = source.chars().take(30).collect();
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO subagent_runs (id, parent_conversation_id, child_conversation_id, title, prompt, status, created_at, batch_id, role, model, workspace, source)
                     VALUES ($1,$2,$3,$4,$5,'running',$6,$7,$8,$9,$10,$11)
                     RETURNING *",
                    &[
                        &rid, &p_cid, &c_cid, &title_s, &prompt_s, &now, &bid, &role_s, &model_s,
                        &ws_s, &src_s,
                    ],
                )
                .map_err(|e| anyhow!("pg subagent_run_create: {e}"))?;
            Ok(row_to_subagent_run(&row))
        })
    }

    pub fn subagent_run_set_read_only(&self, rid: &str, read_only: bool) {
        let ro = read_only as i64;
        let rid_s = rid.to_string();
        let _ = self.with_client(move |c| {
            c.execute(
                "UPDATE subagent_runs SET read_only = $1 WHERE id = $2",
                &[&ro, &rid_s],
            )
            .map_err(|e| anyhow!("{e}"))?;
            Ok(())
        });
    }

    pub fn subagent_run_get(&self, rid: &str) -> Option<Value> {
        let rid_s = rid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM subagent_runs WHERE id = $1", &[&rid_s])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_subagent_run(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn subagent_run_update(
        &self,
        rid: &str,
        status: Option<&str>,
        result: Option<&str>,
        error: Option<&str>,
        stage: Option<&str>,
        tokens: Option<u64>,
    ) -> Option<Value> {
        let mut builder = PgUpdateBuilder::new();
        if let Some(st) = status {
            builder.push_str("status", st);
            if matches!(st, "done" | "error" | "cancelled") {
                builder.push_real("finished_at", now_ts());
            }
        }
        if let Some(r) = result {
            builder.push_str("result", r.chars().take(20000).collect::<String>());
        }
        if let Some(e) = error {
            builder.push_str("error", e.chars().take(4000).collect::<String>());
        }
        if let Some(s) = stage {
            builder.push_str("stage", s.chars().take(200).collect::<String>());
        }
        if let Some(t) = tokens {
            builder.push_i64("tokens", t.min(i64::MAX as u64) as i64);
        }
        if builder.is_empty() {
            return self.subagent_run_get(rid);
        }
        let rid_s = rid.to_string();
        let rid_sel = rid.to_string();
        self.with_client(move |c| {
            builder
                .execute(c, "subagent_runs", "id = {p1}", [PgVal::Text(rid_s)])
                .map_err(|e| anyhow!("pg subagent_run_update: {e}"))?;
            let row = c
                .query_opt("SELECT * FROM subagent_runs WHERE id = $1", &[&rid_sel])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_subagent_run(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn subagent_runs_list(
        &self,
        parent_cid: Option<&str>,
        limit: usize,
        batch_id: &str,
    ) -> Vec<Value> {
        let p_opt = parent_cid.filter(|s| !s.is_empty()).map(str::to_string);
        let b_s = batch_id.to_string();
        let lim = limit as i64;
        self.with_client(move |c| {
            let mut clauses = Vec::new();
            let mut vals: Vec<Box<dyn ToSql + Sync>> = Vec::new();
            if let Some(ref p) = p_opt {
                vals.push(Box::new(p.clone()));
                clauses.push(format!("parent_conversation_id = ${}", vals.len()));
            }
            if !b_s.is_empty() {
                vals.push(Box::new(b_s.clone()));
                clauses.push(format!("batch_id = ${}", vals.len()));
            }
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!("WHERE {} ", clauses.join(" AND "))
            };
            let order = if !b_s.is_empty() && p_opt.is_none() {
                "ASC"
            } else {
                "DESC"
            };
            vals.push(Box::new(lim));
            let sql = format!(
                "SELECT * FROM subagent_runs {}ORDER BY created_at {} LIMIT ${}",
                where_sql,
                order,
                vals.len()
            );
            let refs: Vec<&(dyn ToSql + Sync)> =
                vals.iter().map(|v| &**v as &(dyn ToSql + Sync)).collect();
            let rows = c.query(&sql, &refs).map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_subagent_run).collect())
        })
        .unwrap_or_default()
    }

    pub fn subagent_active_count(&self, parent_cid: Option<&str>) -> usize {
        let p_opt = parent_cid.filter(|s| !s.is_empty()).map(str::to_string);
        self.with_client(move |c| {
            let cnt: i64 = match p_opt {
                Some(p) => c
                    .query_one(
                        "SELECT COUNT(*) FROM subagent_runs WHERE status IN ('queued', 'running') AND parent_conversation_id = $1",
                        &[&p],
                    )
                    .map_err(|e| anyhow!("{e}"))?
                    .get(0),
                None => c
                    .query_one(
                        "SELECT COUNT(*) FROM subagent_runs WHERE status IN ('queued', 'running')",
                        &[],
                    )
                    .map_err(|e| anyhow!("{e}"))?
                    .get(0),
            };
            Ok(cnt as usize)
        })
        .unwrap_or(0)
    }

    pub fn subagent_batches_list(&self, parent_cid: Option<&str>, limit: usize) -> Vec<Value> {
        let p_opt = parent_cid.filter(|s| !s.is_empty()).map(str::to_string);
        let lim = limit.clamp(1, 1000) as i64;
        self.with_client(move |c| {
            let rows = match p_opt {
                Some(p) => c.query(
                    "SELECT batch_id, COUNT(*) AS n, COALESCE(SUM(tokens), 0)::bigint AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended
                     FROM subagent_runs WHERE batch_id != '' AND parent_conversation_id = $1 GROUP BY batch_id ORDER BY started DESC LIMIT $2",
                    &[&p, &lim],
                ),
                None => c.query(
                    "SELECT batch_id, COUNT(*) AS n, COALESCE(SUM(tokens), 0)::bigint AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended
                     FROM subagent_runs WHERE batch_id != '' GROUP BY batch_id ORDER BY started DESC LIMIT $1",
                    &[&lim],
                ),
            }
            .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_object).collect())
        })
        .unwrap_or_default()
    }

    pub fn subagent_run_add_message(&self, rid: &str, role: &str, text: &str) -> Option<Value> {
        let rid_s = rid.to_string();
        let role_s: String = role.chars().take(20).collect();
        let text_s: String = text.chars().take(8000).collect();
        let ts = now_ts();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let Some(row) = tx
                .query_opt(
                    "SELECT messages_json FROM subagent_runs WHERE id = $1 FOR UPDATE",
                    &[&rid_s],
                )
                .map_err(|e| anyhow!("{e}"))?
            else {
                return Ok(None);
            };
            let raw: String = row.get(0);
            let mut arr: Vec<Value> = serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            const MAX_SUBAGENT_MESSAGES: usize = 200;
            arr.push(json!({"role": role_s, "text": text_s, "ts": ts}));
            if arr.len() > MAX_SUBAGENT_MESSAGES {
                let excess = arr.len() - MAX_SUBAGENT_MESSAGES;
                arr.drain(..excess);
            }
            let js = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string());
            let updated = tx
                .query_opt(
                    "UPDATE subagent_runs SET messages_json = $1 WHERE id = $2 RETURNING *",
                    &[&js, &rid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(updated.map(|r| row_to_subagent_run(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn subagent_run_messages(&self, rid: &str) -> Vec<Value> {
        let Some(run) = self.subagent_run_get(rid) else {
            return Vec::new();
        };
        let raw = run["messages_json"].as_str().unwrap_or("[]");
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    pub fn subagent_batch_stats(&self, batch_id: &str) -> Value {
        let bid = batch_id.to_string();
        let rows: Vec<(String, i64, i64)> = self
            .with_client(move |c| {
                let rs = c
                    .query(
                        "SELECT status, COUNT(*)::bigint, COALESCE(SUM(tokens), 0)::bigint FROM subagent_runs WHERE batch_id = $1 GROUP BY status",
                        &[&bid],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(rs
                    .into_iter()
                    .map(|r| (r.get(0), r.get(1), r.get(2)))
                    .collect())
            })
            .unwrap_or_default();
        let mut total = 0usize;
        let mut done = 0usize;
        let mut failed = 0usize;
        let mut queued = 0usize;
        let mut running = 0usize;
        let mut tokens = 0u64;
        for (st, cnt_i, tok_i) in rows {
            let cnt = cnt_i.max(0) as usize;
            total += cnt;
            tokens = tokens.saturating_add(tok_i.max(0) as u64);
            match st.as_str() {
                "done" => done += cnt,
                "error" | "cancelled" => failed += cnt,
                "queued" => queued += cnt,
                "running" => running += cnt,
                _ => {}
            }
        }
        json!({
            "batch_id": batch_id,
            "total": total,
            "done": done,
            "failed": failed,
            "queued": queued,
            "running": running,
            "tokens": tokens,
            "finished": total > 0 && (done + failed) >= total,
        })
    }
}
