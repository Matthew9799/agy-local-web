use anyhow::Result;
use rusqlite::params;
use serde_json::Value;

use super::row_map::row_to_object;
use super::{hex10, hex12, now_ts, Database};

impl Database {
    pub fn list_personas(&self) -> Vec<Value> {
        // v5.13.0: serve from Postgres replica when enabled; fall back
        // to SQLite on any PG error. Writes always stay on SQLite.
        if self.pg_read_enabled() {
            if let Ok(rows) = self.pg_query(
                "SELECT * FROM personas ORDER BY is_builtin DESC, created_at ASC",
                &[],
            ) {
                return rows.into_iter().map(Value::Object).collect();
            }
        }
        let conn = self.conn();
        let Ok(mut stmt) =
            conn.prepare("SELECT * FROM personas ORDER BY is_builtin DESC, created_at ASC")
        else {
            return Vec::new();
        };
        stmt.query_map([], row_to_object)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn get_persona(&self, pid: &str) -> Option<Value> {
        if self.pg_read_enabled() {
            if let Ok(row) =
                self.pg_query_one("SELECT * FROM personas WHERE id = ?1", &[pid.into()])
            {
                return Some(Value::Object(row));
            }
        }
        let conn = self.conn();
        conn.query_row(
            "SELECT * FROM personas WHERE id = ?1",
            params![pid],
            row_to_object,
        )
        .ok()
    }

    pub fn create_persona(&self, name: &str, instructions: &str) -> Result<Value> {
        let pid = hex10();
        let now = now_ts();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO personas (id, name, instructions, is_builtin, created_at) VALUES (?1, ?2, ?3, 0, ?4)",
            params![pid, name.trim(), instructions.trim(), now],
        )?;
        conn.query_row(
            "SELECT * FROM personas WHERE id = ?1",
            params![pid],
            row_to_object,
        )
        .map_err(Into::into)
    }

    pub fn delete_persona(&self, pid: &str) -> bool {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM personas WHERE id = ?1 AND is_builtin = 0",
            params![pid],
        )
        .unwrap_or(0)
            > 0
    }

    pub fn list_templates(&self) -> Vec<Value> {
        if self.pg_read_enabled() {
            if let Ok(rows) = self.pg_query(
                "SELECT * FROM templates ORDER BY is_builtin DESC, created_at ASC",
                &[],
            ) {
                return rows.into_iter().map(Value::Object).collect();
            }
        }
        let conn = self.conn();
        let Ok(mut stmt) =
            conn.prepare("SELECT * FROM templates ORDER BY is_builtin DESC, created_at ASC")
        else {
            return Vec::new();
        };
        stmt.query_map([], row_to_object)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn create_template(&self, name: &str, prompt: &str) -> Result<Value> {
        let tid = hex10();
        let now = now_ts();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO templates (id, name, prompt, is_builtin, created_at) VALUES (?1, ?2, ?3, 0, ?4)",
            params![tid, name.trim(), prompt.trim(), now],
        )?;
        conn.query_row(
            "SELECT * FROM templates WHERE id = ?1",
            params![tid],
            row_to_object,
        )
        .map_err(Into::into)
    }

    pub fn delete_template(&self, tid: &str) -> bool {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM templates WHERE id = ?1 AND is_builtin = 0",
            params![tid],
        )
        .unwrap_or(0)
            > 0
    }

    pub fn list_artifacts(&self, conversation_id: Option<&str>) -> Vec<Value> {
        if self.pg_read_enabled() {
            let pg_result = match conversation_id {
                Some(cid) => self.pg_query(
                    "SELECT * FROM artifacts WHERE conversation_id = ?1 ORDER BY created_at DESC LIMIT 100",
                    &[cid.into()],
                ),
                None => self.pg_query(
                    "SELECT * FROM artifacts ORDER BY created_at DESC LIMIT 100",
                    &[],
                ),
            };
            if let Ok(rows) = pg_result {
                return rows.into_iter().map(Value::Object).collect();
            }
        }
        let conn = self.conn();
        if let Some(cid) = conversation_id {
            let Ok(mut stmt) = conn.prepare("SELECT * FROM artifacts WHERE conversation_id = ?1 ORDER BY created_at DESC LIMIT 100") else {
                return Vec::new();
            };
            stmt.query_map(params![cid], row_to_object)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        } else {
            let Ok(mut stmt) =
                conn.prepare("SELECT * FROM artifacts ORDER BY created_at DESC LIMIT 100")
            else {
                return Vec::new();
            };
            stmt.query_map([], row_to_object)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        }
    }

    pub fn create_artifact(
        &self,
        cid: &str,
        title: &str,
        content: &str,
        kind: &str,
    ) -> Result<Value> {
        let aid = hex12();
        let now = now_ts();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO artifacts (id, conversation_id, title, kind, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                aid,
                cid,
                &title.trim().chars().take(120).collect::<String>(),
                kind,
                content,
                now
            ],
        )?;
        conn.query_row(
            "SELECT * FROM artifacts WHERE id = ?1",
            params![aid],
            row_to_object,
        )
        .map_err(Into::into)
    }

    pub fn delete_artifact(&self, aid: &str) -> bool {
        let conn = self.conn();
        conn.execute("DELETE FROM artifacts WHERE id = ?1", params![aid])
            .unwrap_or(0)
            > 0
    }
}
