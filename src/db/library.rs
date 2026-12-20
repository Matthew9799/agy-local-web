use anyhow::{anyhow, Result};
use serde_json::Value;

use super::row_map::row_to_object;
use super::{hex10, hex12, now_ts, Database};

impl Database {
    pub fn list_personas(&self) -> Vec<Value> {
        self.with_client(|c| {
            let rows = c
                .query(
                    "SELECT * FROM personas ORDER BY is_builtin DESC, created_at ASC",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_object).collect())
        })
        .unwrap_or_default()
    }

    pub fn get_persona(&self, pid: &str) -> Option<Value> {
        let p = pid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM personas WHERE id = $1", &[&p])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_object(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn create_persona(&self, name: &str, instructions: &str) -> Result<Value> {
        let pid = hex10();
        let now = now_ts();
        let cname = name.trim().to_string();
        let cinstr = instructions.trim().to_string();
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO personas (id, name, instructions, is_builtin, created_at)
                     VALUES ($1, $2, $3, 0, $4) RETURNING *",
                    &[&pid, &cname, &cinstr, &now],
                )
                .map_err(|e| anyhow!("pg create_persona: {e}"))?;
            Ok(row_to_object(&row))
        })
    }

    pub fn delete_persona(&self, pid: &str) -> bool {
        let p = pid.to_string();
        self.with_client(move |c| {
            c.execute(
                "DELETE FROM personas WHERE id = $1 AND is_builtin = 0",
                &[&p],
            )
            .map_err(|e| anyhow!("{e}"))
        })
        .unwrap_or(0)
            > 0
    }

    pub fn list_templates(&self) -> Vec<Value> {
        self.with_client(|c| {
            let rows = c
                .query(
                    "SELECT * FROM templates ORDER BY is_builtin DESC, created_at ASC",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_object).collect())
        })
        .unwrap_or_default()
    }

    pub fn create_template(&self, name: &str, prompt: &str) -> Result<Value> {
        let tid = hex10();
        let now = now_ts();
        let cname = name.trim().to_string();
        let cprompt = prompt.trim().to_string();
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO templates (id, name, prompt, is_builtin, created_at)
                     VALUES ($1, $2, $3, 0, $4) RETURNING *",
                    &[&tid, &cname, &cprompt, &now],
                )
                .map_err(|e| anyhow!("pg create_template: {e}"))?;
            Ok(row_to_object(&row))
        })
    }

    pub fn delete_template(&self, tid: &str) -> bool {
        let t = tid.to_string();
        self.with_client(move |c| {
            c.execute(
                "DELETE FROM templates WHERE id = $1 AND is_builtin = 0",
                &[&t],
            )
            .map_err(|e| anyhow!("{e}"))
        })
        .unwrap_or(0)
            > 0
    }

    pub fn list_artifacts(&self, conversation_id: Option<&str>) -> Vec<Value> {
        self.list_artifacts_for_user(conversation_id, "", true)
    }

    pub fn list_artifacts_for_user(
        &self,
        conversation_id: Option<&str>,
        owner_username: &str,
        is_root: bool,
    ) -> Vec<Value> {
        let cid_opt = conversation_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let owner_norm = owner_username.trim().to_ascii_lowercase();
        self.with_client(move |c| {
            let rows = match (cid_opt, is_root) {
                (Some(cid), true) => c.query(
                    "SELECT * FROM artifacts WHERE conversation_id = $1 ORDER BY created_at DESC LIMIT 100",
                    &[&cid],
                ),
                (None, true) => c.query(
                    "SELECT * FROM artifacts ORDER BY created_at DESC LIMIT 100",
                    &[],
                ),
                (Some(cid), false) => c.query(
                    "SELECT a.* FROM artifacts a
                     JOIN conversations c ON c.id = a.conversation_id
                     WHERE a.conversation_id = $1 AND lower(c.owner_username) = $2
                     ORDER BY a.created_at DESC LIMIT 100",
                    &[&cid, &owner_norm],
                ),
                (None, false) => c.query(
                    "SELECT a.* FROM artifacts a
                     JOIN conversations c ON c.id = a.conversation_id
                     WHERE lower(c.owner_username) = $1
                     ORDER BY a.created_at DESC LIMIT 100",
                    &[&owner_norm],
                ),
            }
            .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_object).collect())
        })
        .unwrap_or_default()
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
        let cid_s = cid.to_string();
        let ctitle: String = title.trim().chars().take(120).collect();
        let kind_s = kind.to_string();
        let content_s = content.to_string();
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO artifacts (id, conversation_id, title, kind, content, created_at)
                     VALUES ($1, $2, $3, $4, $5, $6) RETURNING *",
                    &[&aid, &cid_s, &ctitle, &kind_s, &content_s, &now],
                )
                .map_err(|e| anyhow!("pg create_artifact: {e}"))?;
            Ok(row_to_object(&row))
        })
    }

    pub fn get_artifact_conversation_id(&self, aid: &str) -> Option<String> {
        let a = aid.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT conversation_id FROM artifacts WHERE id = $1", &[&a])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.and_then(|r| r.try_get::<_, String>(0).ok()))
        })
        .ok()?
    }

    pub fn delete_artifact(&self, aid: &str) -> bool {
        let a = aid.to_string();
        self.with_client(move |c| {
            c.execute("DELETE FROM artifacts WHERE id = $1", &[&a])
                .map_err(|e| anyhow!("{e}"))
        })
        .unwrap_or(0)
            > 0
    }

    pub fn set_file_owner(
        &self,
        kind: &str,
        stored_name: &str,
        owner_username: &str,
        conversation_id: &str,
    ) -> Result<()> {
        let id = hex12();
        let kind_s = kind.trim().to_ascii_lowercase();
        let sn = stored_name.trim().to_string();
        let owner = owner_username.trim().to_ascii_lowercase();
        let cid = conversation_id.trim().to_string();
        let now = now_ts();
        self.with_client(move |c| {
            c.execute(
                "INSERT INTO file_owners (id, kind, stored_name, owner_username, conversation_id, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (kind, stored_name) DO UPDATE SET
                   owner_username = EXCLUDED.owner_username,
                   conversation_id = EXCLUDED.conversation_id",
                &[&id, &kind_s, &sn, &owner, &cid, &now],
            )
            .map_err(|e| anyhow!("pg set_file_owner: {e}"))?;
            Ok(())
        })
    }

    /// Check if `username` (or root) may access a stored upload/shared file.
    /// Legacy files written before `file_owners` existed return `is_root` only (fail closed for non-root).
    pub fn user_owns_file(
        &self,
        kind: &str,
        stored_name: &str,
        username: &str,
        is_root: bool,
    ) -> bool {
        if is_root {
            return true;
        }
        let kind_s = kind.trim().to_ascii_lowercase();
        let sn = stored_name.trim().to_string();
        let norm = username.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return false;
        }
        self.with_client(move |c| {
            let row = c
                .query_opt(
                    "SELECT owner_username, conversation_id FROM file_owners WHERE kind = $1 AND stored_name = $2",
                    &[&kind_s, &sn],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let Some(r) = row else {
                return Ok(false);
            };
            let owner: String = r.try_get(0).unwrap_or_default();
            Ok(!owner.is_empty() && owner.eq_ignore_ascii_case(&norm))
        })
        .unwrap_or(false)
    }
}
