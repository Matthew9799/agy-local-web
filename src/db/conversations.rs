use anyhow::Result;
use rusqlite::params;
use serde_json::{json, Value};

use super::row_map::{row_to_conv, row_to_msg, sanitize_reasoning_level, SqlUpdateBuilder};
use super::{hex12, now_ts, Database};

impl Database {
    #[allow(clippy::too_many_arguments)]
    pub fn create_conversation(
        &self,
        title: &str,
        workspace: &str,
        proxy_mode: &str,
        backend: &str,
        model: &str,
        persona_id: &str,
        lightweight: bool,
        allow_all_tools: bool,
        allow_outside_reads: bool,
        review_file_edits: bool,
        mcp_servers: &[String],
        reasoning_level: &str,
    ) -> Result<Value> {
        let cid = hex12();
        let now = now_ts();
        let mcp_json = serde_json::to_string(mcp_servers)?;
        let clean_rl = sanitize_reasoning_level(Some(reasoning_level));
        let conn = self.conn();
        conn.execute(
            "INSERT INTO conversations (id, title, workspace, proxy_mode, backend, model, persona_id, lightweight, allow_all_tools, allow_outside_reads, review_file_edits, mcp_servers_json, reasoning_level, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                cid,
                title,
                workspace,
                proxy_mode,
                backend,
                model,
                persona_id,
                lightweight as i64,
                allow_all_tools as i64,
                allow_outside_reads as i64,
                review_file_edits as i64,
                mcp_json,
                clean_rl,
                now,
                now
            ],
        )?;
        conn.query_row(
            "SELECT * FROM conversations WHERE id = ?1",
            params![cid],
            row_to_conv,
        )
        .map_err(Into::into)
    }

    pub fn get_conversation(&self, cid: &str) -> Option<Value> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT * FROM conversations WHERE id = ?1",
            params![cid],
            row_to_conv,
        )
        .ok()
    }

    pub fn list_conversations(&self, query: &str) -> Vec<Value> {
        self.list_conversations_for_user(query, "", true)
    }

    pub fn list_conversations_for_user(
        &self,
        query: &str,
        owner_username: &str,
        is_root: bool,
    ) -> Vec<Value> {
        let conn = self.read_conn();
        let q = query.trim();
        let owner_norm = owner_username.trim().to_ascii_lowercase();
        let owner_filter = if is_root {
            ""
        } else {
            " AND lower(c.owner_username) = ?2"
        };
        let owner_filter_no_alias = if is_root {
            ""
        } else {
            " AND lower(owner_username) = ?1"
        };
        let sql = if q.is_empty() {
            format!(
                "SELECT * FROM conversations
                 WHERE title NOT LIKE '[Subagent] %'
                   AND id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != ''){}
                 ORDER BY pinned DESC, updated_at DESC",
                owner_filter_no_alias
            )
        } else {
            format!(
                "SELECT DISTINCT c.* FROM conversations c
                 LEFT JOIN messages m ON m.conversation_id = c.id AND m.hidden = 0
                 WHERE c.title NOT LIKE '[Subagent] %'
                   AND c.id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != '')
                   AND (c.title LIKE ?1 ESCAPE '\\' OR c.workspace LIKE ?1 ESCAPE '\\' OR m.content LIKE ?1 ESCAPE '\\'){}
                 ORDER BY c.pinned DESC, c.updated_at DESC",
                owner_filter
            )
        };
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        let rows = if q.is_empty() {
            if is_root {
                stmt.query_map([], row_to_conv)
            } else {
                stmt.query_map(params![owner_norm], row_to_conv)
            }
        } else {
            let escaped = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let like = format!("%{}%", escaped);
            if is_root {
                stmt.query_map(params![like], row_to_conv)
            } else {
                stmt.query_map(params![like, owner_norm], row_to_conv)
            }
        };
        rows.ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn set_conversation_owner(&self, cid: &str, owner_username: &str) {
        let owner = owner_username.trim().to_ascii_lowercase();
        let conn = self.conn();
        let _ = conn.execute(
            "UPDATE conversations SET owner_username = ?1 WHERE id = ?2",
            params![owner, cid],
        );
    }

    pub fn user_owns_conversation(&self, cid: &str, username: &str, is_root: bool) -> bool {
        if is_root {
            return self.get_conversation(cid).is_some();
        }
        let norm = username.trim().to_ascii_lowercase();
        let conn = self.read_conn();
        conn.query_row(
            "SELECT owner_username FROM conversations WHERE id = ?1",
            params![cid],
            |r| r.get::<_, String>(0),
        )
        .map(|owner| owner.trim().eq_ignore_ascii_case(&norm))
        .unwrap_or(false)
    }

    pub fn update_conversation_fields(
        &self,
        cid: &str,
        updates: &serde_json::Map<String, Value>,
    ) -> Option<Value> {
        let mut builder = SqlUpdateBuilder::new();
        let summary_only = updates.len() == 1 && updates.contains_key("summary");

        for (k, v) in updates {
            match k.as_str() {
                "title"
                | "workspace"
                | "proxy_mode"
                | "backend"
                | "model"
                | "persona_id"
                | "sdk_conversation_id"
                | "summary" => {
                    if let Some(s) = v.as_str() {
                        builder.push_str(k, s);
                    }
                }
                "reasoning_level" => {
                    if let Some(s) = v.as_str() {
                        builder.push_str("reasoning_level", sanitize_reasoning_level(Some(s)));
                    }
                }
                "context_used" => {
                    if let Some(n) = v.as_i64() {
                        builder.push_i64("context_used", n.max(0));
                    }
                }
                "lightweight"
                | "allow_all_tools"
                | "allow_outside_reads"
                | "review_file_edits"
                | "pinned" => {
                    if let Some(b) = v.as_bool() {
                        builder.push_i64(k, b as i64);
                    }
                }
                "mcp_servers" if v.is_array() => {
                    let js = serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string());
                    builder.push_str("mcp_servers_json", js);
                }
                _ => {}
            }
        }
        if builder.is_empty() {
            return self.get_conversation(cid);
        }
        let now = now_ts();
        if summary_only {
            builder.push_real("summary_updated_at", now);
        } else {
            builder.push_real("updated_at", now);
        }
        let conn = self.conn();
        if let Err(e) = builder.execute(
            &conn,
            "conversations",
            "id = ?",
            [rusqlite::types::Value::Text(cid.to_string())],
        ) {
            tracing::error!(cid, error = %e, "failed to update conversation fields");
        }
        conn.query_row(
            "SELECT * FROM conversations WHERE id = ?1",
            params![cid],
            row_to_conv,
        )
        .ok()
    }

    pub fn delete_conversation(&self, cid: &str) -> bool {
        let mut conn = self.conn();
        let Ok(tx) = conn.transaction() else {
            return false;
        };
        let mut cids_to_del = vec![cid.to_string()];
        let mut idx = 0;
        while idx < cids_to_del.len() && cids_to_del.len() < 512 {
            let cur = cids_to_del[idx].clone();
            idx += 1;
            if let Ok(mut stmt) = tx.prepare(
                "SELECT DISTINCT child_conversation_id FROM subagent_runs WHERE parent_conversation_id = ?1 AND child_conversation_id != ''",
            ) {
                if let Ok(rows) = stmt.query_map(params![cur], |r| r.get::<_, String>(0)) {
                    for child in rows.flatten() {
                        if !cids_to_del.contains(&child) {
                            cids_to_del.push(child);
                        }
                    }
                }
            }
        }
        for target in &cids_to_del {
            let _ = tx.execute(
                "DELETE FROM workflow_steps WHERE workflow_id IN (SELECT id FROM workflows WHERE parent_conversation_id = ?1)",
                params![target],
            );
            let _ = tx.execute(
                "DELETE FROM agent_resume_notes WHERE conversation_id = ?1",
                params![target],
            );
            let _ = tx.execute(
                "DELETE FROM plan_steps WHERE conversation_id = ?1",
                params![target],
            );
            let _ = tx.execute(
                "DELETE FROM settings WHERE key IN (?1, ?2)",
                params![
                    format!("compaction_anchor:{}", target),
                    format!("live_transcript:{}", target)
                ],
            );
        }
        let mut count = 0usize;
        for target in cids_to_del.iter().rev() {
            let c = tx
                .execute("DELETE FROM conversations WHERE id = ?1", params![target])
                .unwrap_or(0);
            if target == cid {
                count = c;
            }
        }
        tx.commit().is_ok() && count > 0
    }

    pub fn fork_conversation(&self, cid: &str, up_to_message_id: Option<&str>) -> Option<Value> {
        let mut conn = self.conn();
        let orig = conn
            .query_row(
                "SELECT * FROM conversations WHERE id = ?1",
                params![cid],
                row_to_conv,
            )
            .ok()?;
        let msgs: Vec<Value> = {
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC, rowid ASC",
                )
                .ok()?;
            let rows: Vec<Value> = stmt
                .query_map(params![cid], row_to_msg)
                .ok()?
                .flatten()
                .collect();
            rows
        };

        let mut kept = Vec::new();
        for m in msgs {
            if let Some(stop_id) = up_to_message_id {
                if m["id"].as_str() == Some(stop_id) {
                    break;
                }
            }
            kept.push(m);
        }

        let new_cid = hex12();
        let now = now_ts();
        let mcps: Vec<String> = orig["mcp_servers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let mcp_json = serde_json::to_string(&mcps).unwrap_or_else(|_| "[]".to_string());
        let clean_rl = sanitize_reasoning_level(orig["reasoning_level"].as_str());

        let tx = conn.transaction().ok()?;
        tx.execute(
            "INSERT INTO conversations (id, title, workspace, proxy_mode, backend, model, persona_id, lightweight, allow_all_tools, allow_outside_reads, review_file_edits, mcp_servers_json, reasoning_level, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                new_cid,
                format!("{} (fork)", orig["title"].as_str().unwrap_or("Chat")),
                orig["workspace"].as_str().unwrap_or("/workspace"),
                orig["proxy_mode"].as_str().unwrap_or("direct"),
                orig["backend"].as_str().unwrap_or("strata"),
                orig["model"].as_str().unwrap_or("auto"),
                orig["persona_id"].as_str().unwrap_or("default"),
                orig["lightweight"].as_bool().unwrap_or(true) as i64,
                orig["allow_all_tools"].as_bool().unwrap_or(false) as i64,
                orig["allow_outside_reads"].as_bool().unwrap_or(true) as i64,
                orig["review_file_edits"].as_bool().unwrap_or(true) as i64,
                mcp_json,
                clean_rl,
                now,
                now,
            ],
        )
        .ok()?;

        for (idx, m) in kept.iter().enumerate() {
            let mid = hex12();
            let mts = now + (idx as f64) * 1e-6;
            let hidden = m["hidden"].as_i64().unwrap_or(0) != 0;
            let tj = serde_json::to_string(&m["tools"]).unwrap_or_else(|_| "[]".to_string());
            let uj = serde_json::to_string(&m["usage"]).unwrap_or_else(|_| "{}".to_string());
            let sj = serde_json::to_string(&m["segments"]).unwrap_or_else(|_| "[]".to_string());
            tx.execute(
                "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, usage_json, segments_json, hidden, status, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![
                    mid,
                    new_cid,
                    m["role"].as_str().unwrap_or("user"),
                    m["content"].as_str().unwrap_or(""),
                    m["thoughts"].as_str().unwrap_or(""),
                    tj,
                    uj,
                    sj,
                    hidden as i64,
                    m["status"].as_str().unwrap_or("done"),
                    mts,
                ],
            )
            .ok()?;
        }
        tx.commit().ok()?;
        conn.query_row(
            "SELECT * FROM conversations WHERE id = ?1",
            params![new_cid],
            row_to_conv,
        )
        .ok()
    }

    pub fn build_conversation_context_snippet(&self, cid: &str, max_chars: usize) -> Option<Value> {
        let conv = self.get_conversation(cid)?;
        let mut parts = vec![
            format!("Title: {}", conv["title"].as_str().unwrap_or("")),
            format!("Workspace: {}", conv["workspace"].as_str().unwrap_or("")),
        ];
        if let Some(s) = conv["summary"].as_str().filter(|s| !s.is_empty()) {
            parts.push(format!("Summary: {}", s));
        }
        if let Some(note) = self
            .agent_note_get(cid)
            .and_then(|n| n["note"].as_str().map(String::from))
        {
            if !note.trim().is_empty() {
                parts.push(format!(
                    "Resume note: {}",
                    note.trim().chars().take(1200).collect::<String>()
                ));
            }
        }
        let header = parts.join("\n");
        let msg_budget = max_chars.saturating_sub(header.chars().count() + 5);
        let msgs: Vec<(String, String)> = {
            let conn = self.conn();
            let Ok(mut stmt) = conn.prepare(
                "SELECT role, content FROM messages WHERE conversation_id = ?1 AND hidden = 0 AND role IN ('user', 'assistant') ORDER BY created_at DESC, rowid DESC",
            ) else {
                return None;
            };
            stmt.query_map(params![cid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
        };
        let mut blocks = Vec::new();
        let mut used = 0usize;
        for (role, content) in msgs {
            let txt = content.trim();
            if txt.is_empty() {
                continue;
            }
            let block = format!("{}: {}", role.to_uppercase(), txt);
            let sep_len = if blocks.is_empty() { 0 } else { 2 };
            let block_len = block.chars().count() + sep_len;
            if used + block_len > msg_budget && !blocks.is_empty() {
                break;
            }
            blocks.push(block);
            used += block_len;
        }
        blocks.reverse();
        let mut full = header;
        if !blocks.is_empty() && msg_budget > 0 {
            full.push_str("\n---\n");
            full.push_str(&blocks.join("\n\n"));
        }
        let clipped: String = full.chars().take(max_chars).collect();
        Some(json!({
            "conversation_id": cid,
            "title": conv["title"],
            "workspace": conv["workspace"],
            "summary": conv["summary"],
            "snippet": clipped,
        }))
    }
}
