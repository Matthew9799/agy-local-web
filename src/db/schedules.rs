use anyhow::{anyhow, Result};
use serde_json::Value;

use super::row_map::{row_to_object, row_to_schedule, PgUpdateBuilder, PgVal};
use super::{hex10, hex12, now_ts, Database};

impl Database {
    pub fn try_list_schedules(&self) -> Result<Vec<Value>> {
        self.with_client(|c| {
            let rows = c
                .query(
                    "SELECT * FROM schedules ORDER BY created_at ASC LIMIT 500",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_schedule).collect())
        })
    }

    pub fn list_schedules(&self) -> Vec<Value> {
        self.try_list_schedules().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "list_schedules failed; returning empty vec");
            Vec::new()
        })
    }

    /// Index-backed query using `idx_schedules_enabled_next` (`WHERE enabled = 1`)
    /// so the 30s scheduler evaluator never full-scans disabled schedules.
    pub fn list_enabled_schedules(&self) -> Vec<Value> {
        self.with_client(|c| {
            let rows = c
                .query(
                    "SELECT * FROM schedules WHERE enabled = 1 ORDER BY next_run_at ASC NULLS FIRST LIMIT 500",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_schedule).collect())
        })
        .unwrap_or_default()
    }

    pub fn get_schedule(&self, sid: &str) -> Option<Value> {
        let sid_s = sid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM schedules WHERE id = $1", &[&sid_s])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_schedule(&r)))
        })
        .ok()
        .flatten()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_schedule(
        &self,
        name: &str,
        cron_expr: &str,
        prompt: &str,
        workspace: &str,
        backend: &str,
        persona_id: &str,
        enabled: bool,
        next_run_at: Option<f64>,
        steps: &[Value],
    ) -> Result<Value> {
        let sid = hex10();
        let now = now_ts();
        let steps_json = serde_json::to_string(steps)?;
        let name_s = name.trim().to_string();
        let cron_s = cron_expr.trim().to_string();
        let prompt_s = prompt.to_string();
        let ws_s = workspace.to_string();
        let be_s = backend.to_string();
        let pid_s = persona_id.to_string();
        let en = enabled as i64;
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO schedules (id, name, cron_expr, prompt, workspace, backend, persona_id, enabled, next_run_at, created_at, steps_json)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
                     RETURNING *",
                    &[
                        &sid, &name_s, &cron_s, &prompt_s, &ws_s, &be_s, &pid_s, &en, &next_run_at,
                        &now, &steps_json,
                    ],
                )
                .map_err(|e| anyhow!("pg create_schedule: {e}"))?;
            Ok(row_to_schedule(&row))
        })
    }

    pub fn update_schedule_fields(
        &self,
        sid: &str,
        updates: &serde_json::Map<String, Value>,
    ) -> Option<Value> {
        let mut builder = PgUpdateBuilder::new();
        for (k, v) in updates {
            match k.as_str() {
                "name"
                | "cron_expr"
                | "prompt"
                | "workspace"
                | "backend"
                | "persona_id"
                | "last_status"
                | "last_output"
                | "last_conversation_id"
                | "workflow_id"
                | "steps_json" => {
                    if let Some(s) = v.as_str() {
                        builder.push_str(k, s);
                    }
                }
                "enabled" => {
                    if let Some(b) = v.as_bool() {
                        builder.push_i64("enabled", b as i64);
                    }
                }
                "last_run_at" | "next_run_at" => {
                    if let Some(f) = v.as_f64() {
                        builder.push_real(k, f);
                    }
                }
                _ => {}
            }
        }
        if builder.is_empty() {
            return self.get_schedule(sid);
        }
        let sid_s = sid.to_string();
        let sid_sel = sid.to_string();
        self.with_client(move |c| {
            builder
                .execute(c, "schedules", "id = {p1}", [PgVal::Text(sid_s)])
                .map_err(|e| anyhow!("pg update_schedule_fields({sid_sel}): {e}"))?;
            let row = c
                .query_opt("SELECT * FROM schedules WHERE id = $1", &[&sid_sel])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_schedule(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn delete_schedule(&self, sid: &str) -> bool {
        let sid_s = sid.to_string();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            tx.execute(
                "DELETE FROM schedule_runs WHERE schedule_id = $1",
                &[&sid_s],
            )
            .map_err(|e| anyhow!("{e}"))?;
            let count = tx
                .execute("DELETE FROM schedules WHERE id = $1", &[&sid_s])
                .map_err(|e| anyhow!("{e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(count > 0)
        })
        .unwrap_or(false)
    }

    pub fn create_schedule_run(
        &self,
        schedule_id: &str,
        schedule_name: &str,
        status: &str,
    ) -> Result<Value> {
        let rid = hex12();
        let now = now_ts();
        let sid_s = schedule_id.to_string();
        let sname = schedule_name.to_string();
        let st = status.to_string();
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO schedule_runs (id, schedule_id, schedule_name, conversation_id, status, started_at, summary, output)
                     VALUES ($1,$2,$3,'',$4,$5,'','')
                     RETURNING *",
                    &[&rid, &sid_s, &sname, &st, &now],
                )
                .map_err(|e| anyhow!("pg create_schedule_run: {e}"))?;
            Ok(row_to_object(&row))
        })
    }

    pub fn update_schedule_run(&self, run_id: &str, updates: &serde_json::Map<String, Value>) {
        let mut builder = PgUpdateBuilder::new();
        for (k, v) in updates {
            match k.as_str() {
                "conversation_id" | "status" => {
                    if let Some(s) = v.as_str() {
                        builder.push_str(k, s);
                    }
                }
                "summary" => {
                    if let Some(s) = v.as_str() {
                        builder.push_str("summary", s.chars().take(1000).collect::<String>());
                    }
                }
                "output" => {
                    if let Some(s) = v.as_str() {
                        builder.push_str("output", s.chars().take(8000).collect::<String>());
                    }
                }
                "finished_at" => {
                    if let Some(f) = v.as_f64() {
                        builder.push_real("finished_at", f);
                    }
                }
                _ => {}
            }
        }
        if builder.is_empty() {
            return;
        }
        let rid_s = run_id.to_string();
        let rid_log = run_id.to_string();
        let _ = self.with_client(move |c| {
            if let Err(e) = builder.execute(c, "schedule_runs", "id = {p1}", [PgVal::Text(rid_s)]) {
                tracing::warn!("update_schedule_run failed for {rid_log}: {e}");
            }
            Ok(())
        });
    }

    pub fn list_schedule_runs(&self, schedule_id: Option<&str>, limit: usize) -> Vec<Value> {
        let sid_opt = schedule_id.filter(|s| !s.is_empty()).map(str::to_string);
        let lim = limit as i64;
        self.with_client(move |c| {
            let rows = match sid_opt {
                Some(sid) => c.query(
                    "SELECT * FROM schedule_runs WHERE schedule_id = $1 ORDER BY started_at DESC LIMIT $2",
                    &[&sid, &lim],
                ),
                None => c.query(
                    "SELECT * FROM schedule_runs ORDER BY started_at DESC LIMIT $1",
                    &[&lim],
                ),
            }
            .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_object).collect())
        })
        .unwrap_or_default()
    }
}
