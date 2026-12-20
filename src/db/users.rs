//! Multi-user account CRUD, validation, and per-user encrypted TOTP storage.

use anyhow::{anyhow, Result};
use rusqlite::params;
use serde_json::{json, Value};

use super::row_map::row_to_map;
use super::settings::{decrypt_user_secret, encrypt_user_secret};
use super::{now_ts, Database};

pub const ROLE_ROOT: &str = "root";
pub const ROLE_USER: &str = "user";

/// Normalize and validate a username: trimmed lowercase, 2..=64 ASCII chars in `[a-z0-9._-]`.
pub fn normalize_username(raw: &str) -> Result<String> {
    let u = raw.trim().to_ascii_lowercase();
    if !(2..=64).contains(&u.len()) {
        return Err(anyhow!("Username must be between 2 and 64 characters"));
    }
    if !u
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    {
        return Err(anyhow!(
            "Username may only contain letters, numbers, '.', '_', and '-'"
        ));
    }
    if u.starts_with('.') || u.starts_with('-') {
        return Err(anyhow!("Username must start with a letter, digit, or '_'"));
    }
    Ok(u)
}

pub fn normalize_role(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        ROLE_ROOT => Ok(ROLE_ROOT),
        ROLE_USER | "" => Ok(ROLE_USER),
        _ => Err(anyhow!("Role must be 'root' or 'user'")),
    }
}

fn sanitize_user_public(mut map: serde_json::Map<String, Value>) -> Value {
    map.remove("password_hash");
    map.remove("totp_secret");
    map.remove("totp_pending_secret");
    let totp = map
        .get("totp_enabled")
        .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
        .unwrap_or(false);
    let disabled = map
        .get("disabled")
        .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
        .unwrap_or(false);
    map.insert("totp_enabled".to_string(), json!(totp));
    map.insert("disabled".to_string(), json!(disabled));
    Value::Object(map)
}

impl Database {
    /// Fetch internal user row including `password_hash` and decrypted TOTP fields.
    /// Never serialize this directly to HTTP responses — use `get_user_public`.
    pub fn get_user_auth(&self, username: &str) -> Option<Value> {
        let norm = username.trim().to_ascii_lowercase();
        let mut map = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT * FROM users WHERE lower(username) = ?1",
                params![norm],
                row_to_map,
            )
            .ok()?
        };
        let uname = map
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or(&norm)
            .to_string();
        if let Some(Value::String(raw_sec)) = map.get("totp_secret").cloned() {
            let dec = if raw_sec.is_empty() {
                String::new()
            } else {
                decrypt_user_secret(self, &format!("user_totp:{uname}"), raw_sec)
                    .unwrap_or_default()
            };
            map.insert("totp_secret".to_string(), Value::String(dec));
        }
        if let Some(Value::String(raw_pend)) = map.get("totp_pending_secret").cloned() {
            let dec = if raw_pend.is_empty() {
                String::new()
            } else {
                decrypt_user_secret(self, &format!("user_totp_pending:{uname}"), raw_pend)
                    .unwrap_or_default()
            };
            map.insert("totp_pending_secret".to_string(), Value::String(dec));
        }
        let totp_on = map
            .get("totp_enabled")
            .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
            .unwrap_or(false);
        let disabled = map
            .get("disabled")
            .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
            .unwrap_or(false);
        map.insert("totp_enabled".to_string(), json!(totp_on));
        map.insert("disabled".to_string(), json!(disabled));
        Some(Value::Object(map))
    }

    pub fn get_user_public(&self, username: &str) -> Option<Value> {
        let norm = username.trim().to_ascii_lowercase();
        if self.pg_read_enabled() {
            if let Ok(row) = self.pg_query_one(
                "SELECT username, display_name, role, totp_enabled, disabled, created_at, updated_at, last_login_at FROM users WHERE lower(username) = ?1",
                &[norm.as_str().into()],
            ) {
                return Some(sanitize_user_public(row));
            }
        }
        let conn = self.read_conn();
        conn.query_row(
            "SELECT username, display_name, role, totp_enabled, disabled, created_at, updated_at, last_login_at FROM users WHERE lower(username) = ?1",
            params![norm],
            row_to_map,
        )
        .ok()
        .map(sanitize_user_public)
    }

    pub fn list_users(&self) -> Vec<Value> {
        if self.pg_read_enabled() {
            if let Ok(rows) = self.pg_query(
                "SELECT username, display_name, role, totp_enabled, disabled, created_at, updated_at, last_login_at FROM users ORDER BY CASE WHEN role = 'root' THEN 0 ELSE 1 END, created_at ASC",
                &[],
            ) {
                return rows.into_iter().map(sanitize_user_public).collect();
            }
        }
        let conn = self.read_conn();
        let Ok(mut stmt) = conn.prepare(
            "SELECT username, display_name, role, totp_enabled, disabled, created_at, updated_at, last_login_at FROM users ORDER BY CASE WHEN role = 'root' THEN 0 ELSE 1 END, created_at ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map([], row_to_map)
            .ok()
            .map(|r| r.flatten().map(sanitize_user_public).collect())
            .unwrap_or_default()
    }

    pub fn is_user_root(&self, username: &str) -> bool {
        let norm = username.trim().to_ascii_lowercase();
        let conn = self.read_conn();
        conn.query_row(
            "SELECT role, disabled FROM users WHERE lower(username) = ?1",
            params![norm],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .map(|(role, dis)| role == ROLE_ROOT && dis == 0)
        .unwrap_or(false)
    }

    pub fn is_user_disabled(&self, username: &str) -> bool {
        let norm = username.trim().to_ascii_lowercase();
        let conn = self.read_conn();
        conn.query_row(
            "SELECT disabled FROM users WHERE lower(username) = ?1",
            params![norm],
            |r| r.get::<_, i64>(0),
        )
        .map(|dis| dis != 0)
        .unwrap_or(false)
    }

    pub fn count_active_roots(&self) -> i64 {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT COUNT(*) FROM users WHERE role = 'root' AND disabled = 0",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn upsert_user(
        &self,
        username: &str,
        display_name: &str,
        password_hash: &str,
        role: &str,
    ) -> Result<Value> {
        let uname = normalize_username(username)?;
        let clean_role = normalize_role(role)?;
        let clean_display: String = display_name.trim().chars().take(80).collect();
        let now = now_ts();
        {
            let conn = self.conn();
            conn.execute(
                "INSERT INTO users (username, display_name, password_hash, role, totp_enabled, totp_secret, totp_pending_secret, disabled, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 0, '', '', 0, ?5, ?5)
                 ON CONFLICT(username) DO UPDATE SET
                     display_name = CASE WHEN excluded.display_name != '' THEN excluded.display_name ELSE users.display_name END,
                     password_hash = CASE WHEN excluded.password_hash != '' THEN excluded.password_hash ELSE users.password_hash END,
                     role = excluded.role,
                     updated_at = excluded.updated_at",
                params![uname, clean_display, password_hash, clean_role, now],
            )?;
        }
        self.pg_sync_user_best_effort(&uname);
        self.get_user_public(&uname)
            .ok_or_else(|| anyhow!("failed to read back user"))
    }

    pub fn create_user(
        &self,
        username: &str,
        display_name: &str,
        password_hash: &str,
        role: &str,
    ) -> Result<Value> {
        let uname = normalize_username(username)?;
        let clean_role = normalize_role(role)?;
        let clean_display: String = display_name.trim().chars().take(80).collect();
        let now = now_ts();
        {
            let conn = self.conn();
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM users WHERE lower(username) = ?1",
                    params![uname],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if exists > 0 {
                return Err(anyhow!("Username already exists"));
            }
            conn.execute(
                "INSERT INTO users (username, display_name, password_hash, role, totp_enabled, totp_secret, totp_pending_secret, disabled, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 0, '', '', 0, ?5, ?5)",
                params![uname, clean_display, password_hash, clean_role, now],
            )?;
        }
        self.pg_sync_user_best_effort(&uname);
        self.get_user_public(&uname)
            .ok_or_else(|| anyhow!("failed to read back created user"))
    }

    pub fn set_user_password_hash(&self, username: &str, password_hash: &str) -> Result<()> {
        let uname = username.trim().to_ascii_lowercase();
        let now = now_ts();
        let changed = {
            let conn = self.conn();
            conn.execute(
                "UPDATE users SET password_hash = ?1, updated_at = ?2 WHERE lower(username) = ?3",
                params![password_hash, now, uname],
            )?
        };
        if changed == 0 {
            return Err(anyhow!("User not found"));
        }
        self.pg_sync_user_best_effort(&uname);
        Ok(())
    }

    pub fn set_user_totp_pending(&self, username: &str, secret: &str) -> Result<()> {
        let uname = username.trim().to_ascii_lowercase();
        let enc = if secret.is_empty() {
            String::new()
        } else {
            encrypt_user_secret(self, &format!("user_totp_pending:{uname}"), secret)?
        };
        let now = now_ts();
        {
            let conn = self.conn();
            conn.execute(
                "UPDATE users SET totp_pending_secret = ?1, updated_at = ?2 WHERE lower(username) = ?3",
                params![enc, now, uname],
            )?;
        }
        self.pg_sync_user_best_effort(&uname);
        Ok(())
    }

    pub fn set_user_totp_enabled(&self, username: &str, enabled: bool, secret: &str) -> Result<()> {
        let uname = username.trim().to_ascii_lowercase();
        let enc = if enabled && !secret.is_empty() {
            encrypt_user_secret(self, &format!("user_totp:{uname}"), secret)?
        } else {
            String::new()
        };
        let now = now_ts();
        {
            let conn = self.conn();
            conn.execute(
                "UPDATE users SET totp_enabled = ?1, totp_secret = ?2, totp_pending_secret = '', updated_at = ?3 WHERE lower(username) = ?4",
                params![enabled as i64, enc, now, uname],
            )?;
        }
        self.pg_sync_user_best_effort(&uname);
        Ok(())
    }

    pub fn update_user_last_login(&self, username: &str) {
        let uname = username.trim().to_ascii_lowercase();
        let now = now_ts();
        let conn = self.conn();
        let _ = conn.execute(
            "UPDATE users SET last_login_at = ?1, updated_at = ?1 WHERE lower(username) = ?2",
            params![now, uname],
        );
    }

    pub fn update_user_admin(
        &self,
        username: &str,
        display_name: Option<&str>,
        role: Option<&str>,
        disabled: Option<bool>,
        password_hash: Option<&str>,
        reset_totp: bool,
    ) -> Result<Value> {
        let uname = username.trim().to_ascii_lowercase();
        let existing = self
            .get_user_auth(&uname)
            .ok_or_else(|| anyhow!("User not found"))?;
        let cur_role = existing["role"].as_str().unwrap_or(ROLE_USER);
        let cur_disabled = existing["disabled"].as_bool().unwrap_or(false);

        let next_role = match role {
            Some(r) => normalize_role(r)?,
            None => {
                if cur_role == ROLE_ROOT {
                    ROLE_ROOT
                } else {
                    ROLE_USER
                }
            }
        };
        let next_disabled = disabled.unwrap_or(cur_disabled);

        // Guard: never remove the last active root account.
        let was_active_root = cur_role == ROLE_ROOT && !cur_disabled;
        let stays_active_root = next_role == ROLE_ROOT && !next_disabled;
        if was_active_root && !stays_active_root && self.count_active_roots() <= 1 {
            return Err(anyhow!(
                "Cannot demote or disable the last active root user"
            ));
        }

        let next_display: String = match display_name {
            Some(d) => d.trim().chars().take(80).collect(),
            None => existing["display_name"].as_str().unwrap_or("").to_string(),
        };
        let now = now_ts();
        {
            let conn = self.conn();
            conn.execute(
                "UPDATE users SET display_name = ?1, role = ?2, disabled = ?3, updated_at = ?4 WHERE lower(username) = ?5",
                params![next_display, next_role, next_disabled as i64, now, uname],
            )?;
            if let Some(hash) = password_hash {
                conn.execute(
                    "UPDATE users SET password_hash = ?1, updated_at = ?2 WHERE lower(username) = ?3",
                    params![hash, now, uname],
                )?;
            }
            if reset_totp {
                conn.execute(
                    "UPDATE users SET totp_enabled = 0, totp_secret = '', totp_pending_secret = '', updated_at = ?1 WHERE lower(username) = ?2",
                    params![now, uname],
                )?;
            }
        }
        if next_disabled || password_hash.is_some() {
            self.revoke_all_sessions_for_user(&uname);
        }
        self.pg_sync_user_best_effort(&uname);
        self.get_user_public(&uname)
            .ok_or_else(|| anyhow!("User not found"))
    }

    pub fn delete_user(&self, username: &str) -> Result<bool> {
        let uname = username.trim().to_ascii_lowercase();
        let existing = self
            .get_user_auth(&uname)
            .ok_or_else(|| anyhow!("User not found"))?;
        let is_active_root = existing["role"].as_str() == Some(ROLE_ROOT)
            && !existing["disabled"].as_bool().unwrap_or(false);
        if is_active_root && self.count_active_roots() <= 1 {
            return Err(anyhow!("Cannot delete the last active root user"));
        }
        let deleted = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM sessions WHERE lower(username) = ?1",
                params![uname],
            )?;
            tx.execute(
                "DELETE FROM passkeys WHERE lower(username) = ?1",
                params![uname],
            )?;
            let n = tx.execute(
                "DELETE FROM users WHERE lower(username) = ?1",
                params![uname],
            )?;
            tx.commit()?;
            n > 0
        };
        if deleted {
            self.invalidate_session_cache(None);
            self.pg_exec_best_effort(
                "DELETE FROM users WHERE lower(username) = ?1",
                &[uname.as_str().into()],
            );
            self.pg_exec_best_effort(
                "DELETE FROM sessions WHERE lower(username) = ?1",
                &[uname.as_str().into()],
            );
            self.pg_exec_best_effort(
                "DELETE FROM passkeys WHERE lower(username) = ?1",
                &[uname.as_str().into()],
            );
        }
        Ok(deleted)
    }

    pub fn revoke_all_sessions_for_user(&self, username: &str) -> usize {
        let uname = username.trim().to_ascii_lowercase();
        let changed = {
            let conn = self.conn();
            conn.execute(
                "UPDATE sessions SET revoked = 1 WHERE lower(username) = ?1 AND revoked = 0",
                params![uname],
            )
            .unwrap_or(0)
        };
        if changed > 0 {
            self.invalidate_session_cache(None);
        }
        changed
    }

    pub fn pg_sync_user_best_effort(&self, username: &str) {
        if !self.pg_read_enabled() {
            return;
        }
        let uname = username.trim().to_ascii_lowercase();
        let row = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT username, display_name, password_hash, role, totp_enabled, totp_secret, totp_pending_secret, disabled, created_at, updated_at, last_login_at FROM users WHERE lower(username) = ?1",
                params![uname],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, f64>(8)?,
                        r.get::<_, f64>(9)?,
                        r.get::<_, Option<f64>>(10)?,
                    ))
                },
            )
            .ok()
        };
        if let Some((u, dn, ph, role, te, ts, tp, dis, ca, ua, lla)) = row {
            self.pg_exec_best_effort(
                "INSERT INTO users (username, display_name, password_hash, role, totp_enabled, totp_secret, totp_pending_secret, disabled, created_at, updated_at, last_login_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT (username) DO UPDATE SET
                     display_name = EXCLUDED.display_name,
                     password_hash = EXCLUDED.password_hash,
                     role = EXCLUDED.role,
                     totp_enabled = EXCLUDED.totp_enabled,
                     totp_secret = EXCLUDED.totp_secret,
                     totp_pending_secret = EXCLUDED.totp_pending_secret,
                     disabled = EXCLUDED.disabled,
                     updated_at = EXCLUDED.updated_at,
                     last_login_at = EXCLUDED.last_login_at",
                &[
                    u.into(),
                    dn.into(),
                    ph.into(),
                    role.into(),
                    te.into(),
                    ts.into(),
                    tp.into(),
                    dis.into(),
                    ca.into(),
                    ua.into(),
                    lla.into(),
                ],
            );
        }
    }
}
