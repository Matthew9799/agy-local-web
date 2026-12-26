use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::row_map::{row_to_conv, row_to_msg, sanitize_reasoning_level, PgUpdateBuilder, PgVal};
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
        let title_s = title.to_string();
        let ws_s = workspace.to_string();
        let pm_s = proxy_mode.to_string();
        let be_s = backend.to_string();
        let mod_s = model.to_string();
        let pid_s = persona_id.to_string();
        let lw = lightweight as i64;
        let aat = allow_all_tools as i64;
        let aor = allow_outside_reads as i64;
        let rfe = review_file_edits as i64;
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO conversations (id, title, workspace, proxy_mode, backend, model, persona_id, lightweight, allow_all_tools, allow_outside_reads, review_file_edits, mcp_servers_json, reasoning_level, created_at, updated_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
                     RETURNING *",
                    &[
                        &cid, &title_s, &ws_s, &pm_s, &be_s, &mod_s, &pid_s, &lw, &aat, &aor, &rfe,
                        &mcp_json, &clean_rl, &now, &now,
                    ],
                )
                .map_err(|e| anyhow!("pg create_conversation: {e}"))?;
            Ok(row_to_conv(&row))
        })
    }

    pub fn get_conversation(&self, cid: &str) -> Option<Value> {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM conversations WHERE id = $1", &[&cid_s])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_conv(&r)))
        })
        .ok()
        .flatten()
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
        let q = query.trim().to_string();
        let owner_norm = owner_username.trim().to_ascii_lowercase();
        self.with_client(move |c| {
            let rows = if q.is_empty() {
                if is_root {
                    c.query(
                        "SELECT * FROM conversations
                         WHERE title NOT LIKE '[Subagent] %'
                           AND id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != '')
                         ORDER BY pinned DESC, updated_at DESC",
                        &[],
                    )
                } else {
                    c.query(
                        "SELECT * FROM conversations
                         WHERE title NOT LIKE '[Subagent] %'
                           AND id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != '')
                           AND lower(owner_username) = $1
                         ORDER BY pinned DESC, updated_at DESC",
                        &[&owner_norm],
                    )
                }
            } else {
                let escaped = q
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                let like = format!("%{}%", escaped);
                if is_root {
                    c.query(
                        "SELECT DISTINCT c.* FROM conversations c
                         LEFT JOIN messages m ON m.conversation_id = c.id AND m.hidden = 0
                         WHERE c.title NOT LIKE '[Subagent] %'
                           AND c.id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != '')
                           AND (c.title ILIKE $1 ESCAPE '\\' OR c.workspace ILIKE $1 ESCAPE '\\' OR m.content ILIKE $1 ESCAPE '\\')
                         ORDER BY c.pinned DESC, c.updated_at DESC
                         LIMIT 500",
                        &[&like],
                    )
                } else {
                    c.query(
                        "SELECT DISTINCT c.* FROM conversations c
                         LEFT JOIN messages m ON m.conversation_id = c.id AND m.hidden = 0
                         WHERE c.title NOT LIKE '[Subagent] %'
                           AND c.id NOT IN (SELECT child_conversation_id FROM subagent_runs WHERE child_conversation_id != '')
                           AND (c.title ILIKE $1 ESCAPE '\\' OR c.workspace ILIKE $1 ESCAPE '\\' OR m.content ILIKE $1 ESCAPE '\\')
                           AND lower(c.owner_username) = $2
                         ORDER BY c.pinned DESC, c.updated_at DESC
                         LIMIT 500",
                        &[&like, &owner_norm],
                    )
                }
            }
            .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_conv).collect())
        })
        .unwrap_or_default()
    }

    pub fn set_conversation_owner(&self, cid: &str, owner_username: &str) {
        let owner = owner_username.trim().to_ascii_lowercase();
        let cid_s = cid.to_string();
        let _ = self.with_client(move |c| {
            c.execute(
                "UPDATE conversations SET owner_username = $1 WHERE id = $2",
                &[&owner, &cid_s],
            )
            .map_err(|e| anyhow!("{e}"))?;
            Ok(())
        });
    }

    pub fn user_owns_conversation(&self, cid: &str, username: &str, is_root: bool) -> bool {
        if is_root {
            return self.get_conversation(cid).is_some();
        }
        let norm = username.trim().to_ascii_lowercase();
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt(
                    "SELECT owner_username FROM conversations WHERE id = $1",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row
                .and_then(|r| r.try_get::<_, String>(0).ok())
                .map(|o| o.trim().eq_ignore_ascii_case(&norm))
                .unwrap_or(false))
        })
        .unwrap_or(false)
    }

    pub fn update_conversation_fields(
        &self,
        cid: &str,
        updates: &serde_json::Map<String, Value>,
    ) -> Option<Value> {
        let mut builder = PgUpdateBuilder::new();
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
        let cid_s = cid.to_string();
        let cid_sel = cid.to_string();
        self.with_client(move |c| {
            builder
                .execute(c, "conversations", "id = {p1}", [PgVal::Text(cid_s)])
                .map_err(|e| {
                    tracing::error!(cid = %cid_sel, error = %e, "failed to update conversation fields");
                    anyhow!("{e}")
                })?;
            let row = c
                .query_opt("SELECT * FROM conversations WHERE id = $1", &[&cid_sel])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_conv(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn delete_conversation(&self, cid: &str) -> bool {
        let root_cid = cid.to_string();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let rows = tx
                .query(
                    "WITH RECURSIVE tree(id, path) AS (
                        SELECT $1::text, ARRAY[$1::text]
                        UNION ALL
                        SELECT sr.child_conversation_id, t.path || sr.child_conversation_id
                        FROM subagent_runs sr
                        JOIN tree t ON sr.parent_conversation_id = t.id
                        WHERE sr.child_conversation_id != ''
                          AND NOT (sr.child_conversation_id = ANY(t.path))
                    )
                    SELECT DISTINCT id FROM tree",
                    &[&root_cid],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let cids_to_del: Vec<String> = rows.into_iter().map(|r| r.get(0)).collect();
            for target in &cids_to_del {
                tx.execute(
                    "DELETE FROM workflow_steps WHERE workflow_id IN (SELECT id FROM workflows WHERE parent_conversation_id = $1)",
                    &[target],
                )
                .map_err(|e| anyhow!("{e}"))?;
                tx.execute(
                    "DELETE FROM agent_resume_notes WHERE conversation_id = $1",
                    &[target],
                )
                .map_err(|e| anyhow!("{e}"))?;
                tx.execute(
                    "DELETE FROM plan_steps WHERE conversation_id = $1",
                    &[target],
                )
                .map_err(|e| anyhow!("{e}"))?;
                tx.execute(
                    "DELETE FROM llama_kv_snapshots WHERE conversation_id = $1",
                    &[target],
                )
                .map_err(|e| anyhow!("{e}"))?;
                let k1 = format!("compaction_anchor:{target}");
                let k2 = format!("live_transcript:{target}");
                let k3 = format!("reflection_notes:{target}");
                let k4 = format!("llama_conv_slot:{target}");
                tx.execute(
                    "DELETE FROM settings WHERE key IN ($1, $2, $3, $4)",
                    &[&k1, &k2, &k3, &k4],
                )
                .map_err(|e| anyhow!("{e}"))?;
            }
            let mut count = 0u64;
            for target in cids_to_del.iter().rev() {
                let n = tx
                    .execute("DELETE FROM conversations WHERE id = $1", &[target])
                    .map_err(|e| anyhow!("{e}"))?;
                if target == &root_cid {
                    count = n;
                }
            }
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(count > 0)
        })
        .unwrap_or(false)
    }

    pub fn fork_conversation(&self, cid: &str, up_to_message_id: Option<&str>) -> Option<Value> {
        let cid_s = cid.to_string();
        let stop_opt = up_to_message_id.map(str::to_string);
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let Some(orig_row) = tx
                .query_opt("SELECT * FROM conversations WHERE id = $1 FOR SHARE", &[&cid_s])
                .map_err(|e| anyhow!("{e}"))?
            else {
                return Ok(None);
            };
            let orig = row_to_conv(&orig_row);
            let owner = orig["owner_username"].as_str().unwrap_or("").to_string();
            let msg_rows = tx
                .query(
                    "SELECT * FROM messages WHERE conversation_id = $1 ORDER BY created_at ASC, seq ASC",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let msgs: Vec<Value> = msg_rows.iter().map(row_to_msg).collect();
            let mut kept = Vec::new();
            let mut found_stop = stop_opt.is_none();
            for m in msgs {
                if let Some(ref stop_id) = stop_opt {
                    if m["id"].as_str() == Some(stop_id.as_str()) {
                        found_stop = true;
                        break;
                    }
                }
                kept.push(m);
            }
            if !found_stop {
                return Ok(None);
            }
            let new_cid = hex12();
            let now = now_ts();
            let mcps: Vec<String> = orig["mcp_servers"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let mcp_json = serde_json::to_string(&mcps).unwrap_or_else(|_| "[]".to_string());
            let clean_rl = sanitize_reasoning_level(orig["reasoning_level"].as_str());
            let title = format!("{} (fork)", orig["title"].as_str().unwrap_or("Chat"));
            let ws = orig["workspace"].as_str().unwrap_or("/workspace").to_string();
            let pm = orig["proxy_mode"].as_str().unwrap_or("direct").to_string();
            let be = orig["backend"].as_str().unwrap_or("strata").to_string();
            let mo = orig["model"].as_str().unwrap_or("auto").to_string();
            let pid = orig["persona_id"].as_str().unwrap_or("default").to_string();
            let lw = orig["lightweight"].as_bool().unwrap_or(true) as i64;
            let aat = orig["allow_all_tools"].as_bool().unwrap_or(false) as i64;
            let aor = orig["allow_outside_reads"].as_bool().unwrap_or(true) as i64;
            let rfe = orig["review_file_edits"].as_bool().unwrap_or(true) as i64;

            tx.execute(
                "INSERT INTO conversations (id, title, workspace, proxy_mode, backend, model, persona_id, lightweight, allow_all_tools, allow_outside_reads, review_file_edits, mcp_servers_json, reasoning_level, owner_username, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
                &[
                    &new_cid, &title, &ws, &pm, &be, &mo, &pid, &lw, &aat, &aor, &rfe, &mcp_json,
                    &clean_rl, &owner, &now, &now,
                ],
            )
            .map_err(|e| anyhow!("{e}"))?;

            for (idx, m) in kept.iter().enumerate() {
                let mid = hex12();
                let mts = now + (idx as f64) * 1e-6;
                let role = m["role"].as_str().unwrap_or("user").to_string();
                let content = m["content"].as_str().unwrap_or("").to_string();
                let thoughts = m["thoughts"].as_str().unwrap_or("").to_string();
                let tj = serde_json::to_string(&m["tools"]).unwrap_or_else(|_| "[]".to_string());
                let uj = serde_json::to_string(&m["usage"]).unwrap_or_else(|_| "{}".to_string());
                let sj = serde_json::to_string(&m["segments"]).unwrap_or_else(|_| "[]".to_string());
                let hidden = m["hidden"]
                    .as_bool()
                    .or_else(|| m["hidden"].as_i64().map(|n| n != 0))
                    .unwrap_or(false) as i64;
                let raw_status = m["status"].as_str().unwrap_or("done");
                let status = if raw_status == "streaming" {
                    "error".to_string()
                } else {
                    raw_status.to_string()
                };
                tx.execute(
                    "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, usage_json, segments_json, hidden, status, created_at)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
                    &[
                        &mid, &new_cid, &role, &content, &thoughts, &tj, &uj, &sj, &hidden, &status,
                        &mts,
                    ],
                )
                .map_err(|e| anyhow!("{e}"))?;
            }
            let out_row = tx
                .query_one("SELECT * FROM conversations WHERE id = $1", &[&new_cid])
                .map_err(|e| anyhow!("{e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(Some(row_to_conv(&out_row)))
        })
        .ok()
        .flatten()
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
        let cid_s = cid.to_string();
        let msgs: Vec<(String, String)> = self
            .with_client(move |c| {
                let rows = c
                    .query(
                        "SELECT role, content FROM messages WHERE conversation_id = $1 AND hidden = 0 AND role IN ('user', 'assistant') ORDER BY created_at DESC, seq DESC",
                        &[&cid_s],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(rows
                    .into_iter()
                    .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
                    .collect())
            })
            .unwrap_or_default();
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
