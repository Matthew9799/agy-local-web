use anyhow::Result;
use rusqlite::params;
use serde_json::{json, Value};

use super::row_map::{row_to_msg, SqlUpdateBuilder};
use super::{hex12, now_ts, Database};

impl Database {
    #[allow(clippy::too_many_arguments)]
    pub fn add_message(
        &self,
        cid: &str,
        role: &str,
        content: &str,
        thoughts: &str,
        tools: &Value,
        usage: &Value,
        segments: &Value,
        status: &str,
    ) -> Result<Value> {
        self.add_message_with_flags(
            cid, role, content, thoughts, tools, usage, segments, status, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_message_with_flags(
        &self,
        cid: &str,
        role: &str,
        content: &str,
        thoughts: &str,
        tools: &Value,
        usage: &Value,
        segments: &Value,
        status: &str,
        hidden: bool,
    ) -> Result<Value> {
        let mid = hex12();
        let now = now_ts();
        let tj = serde_json::to_string(tools)?;
        let uj = serde_json::to_string(usage)?;
        let sj = serde_json::to_string(segments)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, usage_json, segments_json, hidden, status, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![mid, cid, role, content, thoughts, tj, uj, sj, hidden as i64, status, now],
        )?;
        tx.execute(
            "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
            params![now, cid],
        )?;
        let row = tx.query_row(
            "SELECT * FROM messages WHERE id = ?1",
            params![mid],
            row_to_msg,
        )?;
        tx.commit()?;
        Ok(row)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_message(
        &self,
        mid: &str,
        content: Option<&str>,
        thoughts: Option<&str>,
        tools: Option<&Value>,
        usage: Option<&Value>,
        segments: Option<&Value>,
        status: Option<&str>,
    ) -> Result<()> {
        let mut builder = SqlUpdateBuilder::new();
        if let Some(c) = content {
            builder.push_str("content", c);
        }
        if let Some(t) = thoughts {
            builder.push_str("thoughts", t);
        }
        if let Some(t) = tools {
            builder.push_str("tools_json", serde_json::to_string(t)?);
        }
        if let Some(u) = usage {
            builder.push_str("usage_json", serde_json::to_string(u)?);
        }
        if let Some(s) = segments {
            builder.push_str("segments_json", serde_json::to_string(s)?);
        }
        if let Some(st) = status {
            builder.push_str("status", st);
        }
        if builder.is_empty() {
            return Ok(());
        }
        let conn = self.conn();
        builder.execute(
            &conn,
            "messages",
            "id = ?",
            [rusqlite::types::Value::Text(mid.to_string())],
        )?;
        Ok(())
    }

    pub fn get_messages(&self, cid: &str) -> Vec<Value> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare(
            "SELECT * FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC, rowid ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![cid], row_to_msg)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn count_messages(&self, cid: &str) -> i64 {
        let conn = self.conn();
        conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1 AND hidden = 0",
            params![cid],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn count_messages_since(&self, cid: &str, since_ts: f64) -> i64 {
        let conn = self.conn();
        conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1 AND created_at > ?2",
            params![cid, since_ts],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn last_user_message_ts(&self, cid: &str) -> Option<f64> {
        let conn = self.conn();
        conn.query_row(
            "SELECT MAX(created_at) FROM messages WHERE conversation_id = ?1 AND role = 'user'",
            params![cid],
            |r| r.get::<_, Option<f64>>(0),
        )
        .ok()
        .flatten()
    }

    pub fn get_messages_for_summary(&self, cid: &str, limit: usize) -> Vec<Value> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, conversation_id, role, content, '' AS thoughts, '[]' AS tools_json, '{}' AS usage_json, '[]' AS segments_json, status, created_at
             FROM messages WHERE conversation_id = ?1 AND hidden = 0 ORDER BY created_at DESC, rowid DESC LIMIT ?2",
        ) else {
            return Vec::new();
        };
        let mut rows: Vec<Value> = stmt
            .query_map(params![cid, limit as i64], row_to_msg)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default();
        rows.reverse();
        rows
    }

    pub fn get_messages_page(&self, cid: &str, limit: usize, before_id: Option<&str>) -> Value {
        let conn = self.conn();
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1 AND hidden = 0",
                params![cid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if limit == 0 {
            let Ok(mut stmt) = conn.prepare(
                "SELECT * FROM messages WHERE conversation_id = ?1 AND hidden = 0 ORDER BY created_at ASC, rowid ASC",
            ) else {
                return json!({"messages": [], "total_messages": 0, "has_more": false, "oldest_id": Value::Null});
            };
            let msgs: Vec<Value> = stmt
                .query_map(params![cid], row_to_msg)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default();
            let oldest = msgs
                .first()
                .and_then(|m| m["id"].as_str())
                .map(String::from);
            return json!({"messages": msgs, "total_messages": total, "has_more": false, "oldest_id": oldest});
        }
        let lim_usize = limit.min(500);
        let lim = lim_usize as i64;
        let rows: Vec<Value> = if let Some(bid) = before_id.filter(|s| !s.is_empty()) {
            let cutoff: Option<(f64, i64)> = conn
                .query_row(
                    "SELECT created_at, rowid FROM messages WHERE id = ?1 AND conversation_id = ?2",
                    params![bid, cid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            if let Some((cts, rid)) = cutoff {
                let Ok(mut stmt) = conn.prepare(
                    "SELECT * FROM messages WHERE conversation_id = ?1 AND hidden = 0 AND (created_at < ?2 OR (created_at = ?2 AND rowid < ?3)) ORDER BY created_at DESC, rowid DESC LIMIT ?4",
                ) else {
                    return json!({"messages": [], "total_messages": total, "has_more": false, "oldest_id": Value::Null});
                };
                stmt.query_map(params![cid, cts, rid, lim + 1], row_to_msg)
                    .ok()
                    .map(|r| r.flatten().collect())
                    .unwrap_or_default()
            } else {
                return json!({"messages": [], "total_messages": total, "has_more": false, "oldest_id": Value::Null});
            }
        } else {
            let Ok(mut stmt) = conn.prepare("SELECT * FROM messages WHERE conversation_id = ?1 AND hidden = 0 ORDER BY created_at DESC, rowid DESC LIMIT ?2") else {
                return json!({"messages": [], "total_messages": total, "has_more": false, "oldest_id": Value::Null});
            };
            stmt.query_map(params![cid, lim + 1], row_to_msg)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        };

        let has_more = rows.len() > lim_usize;
        let mut sliced: Vec<Value> = rows.into_iter().take(lim_usize).collect();
        sliced.reverse();
        let oldest = sliced
            .first()
            .and_then(|m| m["id"].as_str())
            .map(String::from);
        json!({
            "messages": sliced,
            "total_messages": total,
            "has_more": has_more,
            "oldest_id": oldest,
        })
    }

    pub fn get_tool_output(&self, mid: &str, tool_id: &str) -> Option<Value> {
        let conn = self.conn();
        let raw: String = conn
            .query_row(
                "SELECT tools_json FROM messages WHERE id = ?1",
                params![mid],
                |r| r.get(0),
            )
            .ok()?;
        let arr = serde_json::from_str::<Value>(&raw)
            .ok()?
            .as_array()?
            .clone();
        arr.into_iter().find(|t| t["id"].as_str() == Some(tool_id))
    }

    pub fn delete_last_turn(&self, cid: &str) -> Option<String> {
        let mut conn = self.conn();
        let tx = conn.transaction().ok()?;
        let mut msgs: Vec<(String, String, String, f64, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, role, content, created_at, rowid FROM messages WHERE conversation_id = ?1 AND hidden = 0 ORDER BY created_at ASC, rowid ASC",
                )
                .ok()?;
            let rows = stmt
                .query_map(params![cid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, f64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .ok()?;
            rows.flatten().collect()
        };
        if msgs.is_empty() {
            return None;
        }
        let mut to_del = Vec::new();
        let mut prompt = None;
        let mut turn_start: Option<(f64, i64)> = None;
        if msgs.last().map(|m| m.1.as_str()) == Some("assistant") {
            let (id, _role, _content, ts, rid) = msgs.pop()?;
            to_del.push(id);
            turn_start = Some((ts, rid));
        }
        if msgs.last().map(|m| m.1.as_str()) == Some("user") {
            let (id, _role, content, ts, rid) = msgs.pop()?;
            prompt = Some(content);
            to_del.push(id);
            turn_start = Some((ts, rid));
        }
        if !to_del.is_empty() {
            for mid in &to_del {
                let _ = tx.execute("DELETE FROM messages WHERE id = ?1", params![mid]);
            }
            if let Some((cts, rid)) = turn_start {
                let _ = tx.execute(
                    "DELETE FROM messages WHERE conversation_id = ?1 AND hidden = 1 AND (created_at > ?2 OR (created_at = ?2 AND rowid >= ?3))",
                    params![cid, cts, rid],
                );
            }
            let _ = tx.execute(
                "DELETE FROM settings WHERE key = ?1",
                params![format!("live_transcript:{}", cid)],
            );
        }
        if tx.commit().is_err() {
            return None;
        }
        prompt
    }
}
