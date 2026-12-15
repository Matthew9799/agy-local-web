use anyhow::Result;
use rusqlite::params;
use serde_json::Value;

use super::row_map::{row_to_object, row_to_schedule, SqlUpdateBuilder};
use super::{hex10, hex12, now_ts, Database};

impl Database {
    pub fn list_schedules(&self) -> Vec<Value> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM schedules ORDER BY created_at ASC") else {
            return Vec::new();
        };
        stmt.query_map([], row_to_schedule)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn get_schedule(&self, sid: &str) -> Option<Value> {
        let conn = self.conn();
        conn.query_row(
            "SELECT * FROM schedules WHERE id = ?1",
            params![sid],
            row_to_schedule,
        )
        .ok()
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
        let conn = self.conn();
        conn.execute(
            "INSERT INTO schedules (id, name, cron_expr, prompt, workspace, backend, persona_id, enabled, next_run_at, created_at, steps_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                sid,
                name.trim(),
                cron_expr.trim(),
                prompt,
                workspace,
                backend,
                persona_id,
                enabled as i64,
                next_run_at,
                now,
                steps_json
            ],
        )?;
        conn.query_row(
            "SELECT * FROM schedules WHERE id = ?1",
            params![sid],
            row_to_schedule,
        )
        .map_err(Into::into)
    }

    pub fn update_schedule_fields(
        &self,
        sid: &str,
        updates: &serde_json::Map<String, Value>,
    ) -> Option<Value> {
        let mut builder = SqlUpdateBuilder::new();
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
        let conn = self.conn();
        if let Err(e) = builder.execute(
            &conn,
            "schedules",
            "id = ?",
            [rusqlite::types::Value::Text(sid.to_string())],
        ) {
            tracing::warn!("update_schedule_fields failed for {sid}: {e}");
        }
        conn.query_row(
            "SELECT * FROM schedules WHERE id = ?1",
            params![sid],
            row_to_schedule,
        )
        .ok()
    }

    pub fn delete_schedule(&self, sid: &str) -> bool {
        let mut conn = self.conn();
        let Ok(tx) = conn.transaction() else {
            return false;
        };
        let _ = tx.execute(
            "DELETE FROM schedule_runs WHERE schedule_id = ?1",
            params![sid],
        );
        let count = tx
            .execute("DELETE FROM schedules WHERE id = ?1", params![sid])
            .unwrap_or(0);
        let _ = tx.commit();
        count > 0
    }

    pub fn create_schedule_run(
        &self,
        schedule_id: &str,
        schedule_name: &str,
        status: &str,
    ) -> Result<Value> {
        let rid = hex12();
        let now = now_ts();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO schedule_runs (id, schedule_id, schedule_name, conversation_id, status, started_at, summary, output)
             VALUES (?1,?2,?3,'',?4,?5,'','')",
            params![rid, schedule_id, schedule_name, status, now],
        )?;
        conn.query_row(
            "SELECT * FROM schedule_runs WHERE id = ?1",
            params![rid],
            row_to_object,
        )
        .map_err(Into::into)
    }

    pub fn update_schedule_run(&self, run_id: &str, updates: &serde_json::Map<String, Value>) {
        let mut builder = SqlUpdateBuilder::new();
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
        let conn = self.conn();
        if let Err(e) = builder.execute(
            &conn,
            "schedule_runs",
            "id = ?",
            [rusqlite::types::Value::Text(run_id.to_string())],
        ) {
            tracing::warn!("update_schedule_run failed for {run_id}: {e}");
        }
    }

    pub fn list_schedule_runs(&self, schedule_id: Option<&str>, limit: usize) -> Vec<Value> {
        let conn = self.conn();
        if let Some(sid) = schedule_id.filter(|s| !s.is_empty()) {
            let Ok(mut stmt) = conn.prepare(
                "SELECT * FROM schedule_runs WHERE schedule_id = ?1 ORDER BY started_at DESC LIMIT ?2",
            ) else {
                return Vec::new();
            };
            stmt.query_map(params![sid, limit as i64], row_to_object)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        } else {
            let Ok(mut stmt) =
                conn.prepare("SELECT * FROM schedule_runs ORDER BY started_at DESC LIMIT ?1")
            else {
                return Vec::new();
            };
            stmt.query_map(params![limit as i64], row_to_object)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        }
    }
}
