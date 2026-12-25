use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::row_map::{row_to_msg, PgUpdateBuilder, PgVal};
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
        let cid_s = cid.to_string();
        let role_s = role.to_string();
        let content_s = content.to_string();
        let thoughts_s = thoughts.to_string();
        let status_s = status.to_string();
        let hid = hidden as i64;
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let row = tx
                .query_one(
                    "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, usage_json, segments_json, hidden, status, created_at)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
                     RETURNING *",
                    &[
                        &mid,
                        &cid_s,
                        &role_s,
                        &content_s,
                        &thoughts_s,
                        &tj,
                        &uj,
                        &sj,
                        &hid,
                        &status_s,
                        &now,
                    ],
                )
                .map_err(|e| anyhow!("pg add_message: {e}"))?;
            tx.execute(
                "UPDATE conversations SET updated_at = $1 WHERE id = $2",
                &[&now, &cid_s],
            )
            .map_err(|e| anyhow!("pg touch conversation: {e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(row_to_msg(&row))
        })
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
        let mut builder = PgUpdateBuilder::new();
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
        let mid_s = mid.to_string();
        self.with_client(move |c| {
            builder.execute(c, "messages", "id = {p1}", [PgVal::Text(mid_s)])?;
            Ok(())
        })
    }

    pub fn try_get_messages(&self, cid: &str) -> Result<Vec<Value>> {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let rows = c
                .query(
                    "SELECT * FROM messages WHERE conversation_id = $1 ORDER BY created_at ASC, seq ASC",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_msg).collect())
        })
    }

    pub fn get_messages(&self, cid: &str) -> Vec<Value> {
        self.try_get_messages(cid).unwrap_or_else(|e| {
            tracing::warn!(cid, error = %e, "get_messages failed; returning empty vec");
            Vec::new()
        })
    }

    /// O(1) check whether a conversation already has at least one user message
    /// (avoids loading the full message history just to detect Turn 1).
    pub fn has_user_message(&self, cid: &str) -> bool {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let exists: bool = c
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE conversation_id = $1 AND role = 'user')",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?
                .get(0);
            Ok(exists)
        })
        .unwrap_or(false)
    }

    /// O(1) lookup for the most recent assistant message's `(prompt_tokens, cache_n)`
    /// without reading `content`/`thoughts`/`tools_json` for the whole conversation.
    pub fn get_last_assistant_usage(&self, cid: &str) -> Option<(i64, i64)> {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let rows = c
                .query(
                    "SELECT usage_json FROM messages
                     WHERE conversation_id = $1 AND role = 'assistant'
                     ORDER BY created_at DESC, seq DESC LIMIT 20",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            for r in rows {
                let raw: String = r.get(0);
                if let Ok(u) = serde_json::from_str::<Value>(&raw) {
                    if let Some(pt) = u["prompt_tokens"].as_i64().filter(|&n| n > 0) {
                        return Ok(Some((pt, u["cache_n"].as_i64().unwrap_or(0))));
                    }
                }
            }
            Ok(None)
        })
        .ok()
        .flatten()
    }

    pub fn count_messages(&self, cid: &str) -> i64 {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let cnt: i64 = c
                .query_one(
                    "SELECT COUNT(*) FROM messages WHERE conversation_id = $1 AND hidden = 0",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?
                .get(0);
            Ok(cnt)
        })
        .unwrap_or(0)
    }

    pub fn count_messages_since(&self, cid: &str, since_ts: f64) -> i64 {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let cnt: i64 = c
                .query_one(
                    "SELECT COUNT(*) FROM messages WHERE conversation_id = $1 AND created_at > $2",
                    &[&cid_s, &since_ts],
                )
                .map_err(|e| anyhow!("{e}"))?
                .get(0);
            Ok(cnt)
        })
        .unwrap_or(0)
    }

    pub fn last_user_message_ts(&self, cid: &str) -> Option<f64> {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let ts: Option<f64> = c
                .query_one(
                    "SELECT MAX(created_at) FROM messages WHERE conversation_id = $1 AND role = 'user'",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?
                .get(0);
            Ok(ts)
        })
        .ok()
        .flatten()
    }

    pub fn get_messages_for_summary(&self, cid: &str, limit: usize) -> Vec<Value> {
        let cid_s = cid.to_string();
        let lim = limit as i64;
        self.with_client(move |c| {
            let rows = c
                .query(
                    "SELECT id, conversation_id, role, content, '' AS thoughts, '[]' AS tools_json, '{}' AS usage_json, '[]' AS segments_json, status, created_at
                     FROM messages WHERE conversation_id = $1 AND hidden = 0
                     ORDER BY created_at DESC, seq DESC LIMIT $2",
                    &[&cid_s, &lim],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let mut out: Vec<Value> = rows.iter().map(row_to_msg).collect();
            out.reverse();
            Ok(out)
        })
        .unwrap_or_default()
    }

    pub fn get_messages_page(&self, cid: &str, limit: usize, before_id: Option<&str>) -> Value {
        let cid_s = cid.to_string();
        let bid_opt = before_id.filter(|s| !s.is_empty()).map(str::to_string);
        self.with_client(move |c| {
            let total: i64 = c
                .query_one(
                    "SELECT COUNT(*) FROM messages WHERE conversation_id = $1 AND hidden = 0",
                    &[&cid_s],
                )
                .map(|r| r.get(0))
                .unwrap_or(0);
            if limit == 0 {
                const MAX_UNBOUNDED_PAGE: i64 = 5_000;
                let rows = c
                    .query(
                        "SELECT * FROM (SELECT * FROM messages WHERE conversation_id = $1 AND hidden = 0 ORDER BY created_at DESC, seq DESC LIMIT $2) sub ORDER BY created_at ASC, seq ASC",
                        &[&cid_s, &MAX_UNBOUNDED_PAGE],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
                let msgs: Vec<Value> = rows.iter().map(row_to_msg).collect();
                let oldest = msgs
                    .first()
                    .and_then(|m| m["id"].as_str())
                    .map(String::from);
                let has_more = total > msgs.len() as i64;
                return Ok(json!({"messages": msgs, "total_messages": total, "has_more": has_more, "oldest_id": oldest}));
            }
            let lim_usize = limit.min(500);
            let lim_plus = (lim_usize as i64) + 1;
            let rows = if let Some(bid) = bid_opt {
                let cutoff: Option<(f64, i64)> = c
                    .query_opt(
                        "SELECT created_at, seq FROM messages WHERE id = $1 AND conversation_id = $2",
                        &[&bid, &cid_s],
                    )
                    .map_err(|e| anyhow!("{e}"))?
                    .map(|r| (r.get(0), r.get(1)));
                let Some((cts, seq)) = cutoff else {
                    return Ok(json!({"messages": [], "total_messages": total, "has_more": false, "oldest_id": Value::Null}));
                };
                c.query(
                    "SELECT * FROM messages WHERE conversation_id = $1 AND hidden = 0 AND (created_at < $2 OR (created_at = $2 AND seq < $3))
                     ORDER BY created_at DESC, seq DESC LIMIT $4",
                    &[&cid_s, &cts, &seq, &lim_plus],
                )
                .map_err(|e| anyhow!("{e}"))?
            } else {
                c.query(
                    "SELECT * FROM messages WHERE conversation_id = $1 AND hidden = 0
                     ORDER BY created_at DESC, seq DESC LIMIT $2",
                    &[&cid_s, &lim_plus],
                )
                .map_err(|e| anyhow!("{e}"))?
            };
            let has_more = rows.len() > lim_usize;
            let mut sliced: Vec<Value> = rows.iter().take(lim_usize).map(row_to_msg).collect();
            sliced.reverse();
            let oldest = sliced
                .first()
                .and_then(|m| m["id"].as_str())
                .map(String::from);
            Ok(json!({
                "messages": sliced,
                "total_messages": total,
                "has_more": has_more,
                "oldest_id": oldest,
            }))
        })
        .unwrap_or_else(|_| json!({"messages": [], "total_messages": 0, "has_more": false, "oldest_id": Value::Null}))
    }

    pub fn get_message_conversation_id(&self, mid: &str) -> Option<String> {
        let mid_s = mid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt(
                    "SELECT conversation_id FROM messages WHERE id = $1",
                    &[&mid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.and_then(|r| r.try_get::<_, String>(0).ok()))
        })
        .ok()?
    }

    pub fn get_tool_output(&self, mid: &str, tool_id: &str) -> Option<Value> {
        let mid_s = mid.to_string();
        let raw: String = self
            .with_client(move |c| {
                let row = c
                    .query_opt("SELECT tools_json FROM messages WHERE id = $1", &[&mid_s])
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(row.and_then(|r| r.try_get::<_, String>(0).ok()))
            })
            .ok()??;
        let arr = serde_json::from_str::<Value>(&raw)
            .ok()?
            .as_array()?
            .clone();
        arr.into_iter().find(|t| t["id"].as_str() == Some(tool_id))
    }

    pub fn delete_last_turn(&self, cid: &str) -> Option<String> {
        let cid_s = cid.to_string();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let rows = tx
                .query(
                    "SELECT id, role, content, created_at, seq FROM messages WHERE conversation_id = $1 AND hidden = 0 ORDER BY created_at DESC, seq DESC LIMIT 2",
                    &[&cid_s],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let mut msgs: Vec<(String, String, String, f64, i64)> = rows
                .into_iter()
                .rev()
                .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
                .collect();
            if msgs.is_empty() {
                return Ok(None);
            }
            let mut to_del = Vec::new();
            let mut prompt = None;
            let mut turn_start: Option<(f64, i64)> = None;
            if msgs.last().map(|m| m.1.as_str()) == Some("assistant") {
                if let Some((id, _role, _content, ts, seq)) = msgs.pop() {
                    to_del.push(id);
                    turn_start = Some((ts, seq));
                }
            }
            if msgs.last().map(|m| m.1.as_str()) == Some("user") {
                if let Some((id, _role, content, ts, seq)) = msgs.pop() {
                    prompt = Some(content);
                    to_del.push(id);
                    turn_start = Some((ts, seq));
                }
            }
            if !to_del.is_empty() {
                for mid in &to_del {
                    tx.execute("DELETE FROM messages WHERE id = $1", &[mid])
                        .map_err(|e| anyhow!("{e}"))?;
                }
                if let Some((cts, seq)) = turn_start {
                    tx.execute(
                        "DELETE FROM messages WHERE conversation_id = $1 AND hidden = 1 AND (created_at > $2 OR (created_at = $2 AND seq >= $3))",
                        &[&cid_s, &cts, &seq],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
                }
                let key = format!("live_transcript:{cid_s}");
                tx.execute("DELETE FROM settings WHERE key = $1", &[&key])
                    .map_err(|e| anyhow!("{e}"))?;
            }
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(prompt)
        })
        .ok()
        .flatten()
    }
}
