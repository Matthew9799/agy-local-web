//! Multi-user account CRUD, validation, and per-user encrypted TOTP storage (Postgres).

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::row_map::row_to_map;
use super::settings::{decrypt_user_secret, encrypt_user_secret};
use super::{now_ts, Database};

pub const ROLE_ROOT: &str = "root";
pub const ROLE_USER: &str = "user";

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
    pub fn get_user_auth(&self, username: &str) -> Option<Value> {
        let norm = username.trim().to_ascii_lowercase();
        let mut map = self
            .with_client(move |c| {
                let row = c
                    .query_opt("SELECT * FROM users WHERE lower(username) = $1", &[&norm])
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(row.map(|r| row_to_map(&r)))
            })
            .ok()??;
        let uname = map
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("")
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
        let map = self
            .with_client(move |c| {
                let row = c
                    .query_opt(
                        "SELECT username, display_name, role, totp_enabled, disabled, created_at, updated_at, last_login_at FROM users WHERE lower(username) = $1",
                        &[&norm],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(row.map(|r| row_to_map(&r)))
            })
            .ok()??;
        Some(sanitize_user_public(map))
    }

    pub fn list_users(&self) -> Vec<Value> {
        self.with_client(|c| {
            let rows = c
                .query(
                    "SELECT username, display_name, role, totp_enabled, disabled, created_at, updated_at, last_login_at FROM users ORDER BY CASE WHEN role = 'root' THEN 0 ELSE 1 END, created_at ASC",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows
                .iter()
                .map(|r| sanitize_user_public(row_to_map(r)))
                .collect())
        })
        .unwrap_or_default()
    }

    pub fn is_user_root(&self, username: &str) -> bool {
        let norm = username.trim().to_ascii_lowercase();
        self.with_client(move |c| {
            let row = c
                .query_opt(
                    "SELECT role, disabled FROM users WHERE lower(username) = $1",
                    &[&norm],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row
                .map(|r| {
                    let role: String = r.get(0);
                    let dis: i64 = r.get(1);
                    role == ROLE_ROOT && dis == 0
                })
                .unwrap_or(false))
        })
        .unwrap_or(false)
    }

    pub fn is_user_disabled(&self, username: &str) -> bool {
        let norm = username.trim().to_ascii_lowercase();
        self.with_client(move |c| {
            let row = c
                .query_opt(
                    "SELECT disabled FROM users WHERE lower(username) = $1",
                    &[&norm],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| r.get::<_, i64>(0) != 0).unwrap_or(false))
        })
        // Fail closed on DB errors so disabled users cannot keep passing auth via session cache.
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "is_user_disabled DB error; failing closed");
            true
        })
    }

    pub fn count_active_roots(&self) -> i64 {
        self.with_client(|c| {
            let cnt: i64 = c
                .query_one(
                    "SELECT COUNT(*) FROM users WHERE role = 'root' AND disabled = 0",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?
                .get(0);
            Ok(cnt)
        })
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
        let clean_role = normalize_role(role)?.to_string();
        let clean_display: String = display_name.trim().chars().take(80).collect();
        let ph = password_hash.to_string();
        let now = now_ts();
        let u_c = uname.clone();
        self.with_client(move |c| {
            c.execute(
                "INSERT INTO users (username, display_name, password_hash, role, totp_enabled, totp_secret, totp_pending_secret, disabled, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, 0, '', '', 0, $5, $5)
                 ON CONFLICT (username) DO UPDATE SET
                     display_name = CASE WHEN EXCLUDED.display_name != '' THEN EXCLUDED.display_name ELSE users.display_name END,
                     password_hash = CASE WHEN EXCLUDED.password_hash != '' THEN EXCLUDED.password_hash ELSE users.password_hash END,
                     role = EXCLUDED.role,
                     updated_at = EXCLUDED.updated_at",
                &[&u_c, &clean_display, &ph, &clean_role, &now],
            )
            .map_err(|e| anyhow!("pg upsert_user: {e}"))?;
            Ok(())
        })?;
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
        let clean_role = normalize_role(role)?.to_string();
        let clean_display: String = display_name.trim().chars().take(80).collect();
        let ph = password_hash.to_string();
        let now = now_ts();
        let u_c = uname.clone();
        self.with_client(move |c| {
            let exists: i64 = c
                .query_one(
                    "SELECT COUNT(*) FROM users WHERE lower(username) = $1",
                    &[&u_c],
                )
                .map_err(|e| anyhow!("{e}"))?
                .get(0);
            if exists > 0 {
                return Err(anyhow!("Username already exists"));
            }
            c.execute(
                "INSERT INTO users (username, display_name, password_hash, role, totp_enabled, totp_secret, totp_pending_secret, disabled, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, 0, '', '', 0, $5, $5)",
                &[&u_c, &clean_display, &ph, &clean_role, &now],
            )
            .map_err(|e| {
                if e.code() == Some(&postgres::error::SqlState::UNIQUE_VIOLATION) {
                    anyhow!("Username already exists")
                } else {
                    anyhow!("pg create_user: {e}")
                }
            })?;
            Ok(())
        })?;
        self.get_user_public(&uname)
            .ok_or_else(|| anyhow!("failed to read back created user"))
    }

    pub fn set_user_password_hash(&self, username: &str, password_hash: &str) -> Result<()> {
        let uname = username.trim().to_ascii_lowercase();
        let ph = password_hash.to_string();
        let now = now_ts();
        let changed = self.with_client(move |c| {
            c.execute(
                "UPDATE users SET password_hash = $1, updated_at = $2 WHERE lower(username) = $3",
                &[&ph, &now, &uname],
            )
            .map_err(|e| anyhow!("pg set_user_password_hash: {e}"))
        })?;
        if changed == 0 {
            return Err(anyhow!("User not found"));
        }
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
        self.with_client(move |c| {
            c.execute(
                "UPDATE users SET totp_pending_secret = $1, updated_at = $2 WHERE lower(username) = $3",
                &[&enc, &now, &uname],
            )
            .map_err(|e| anyhow!("{e}"))?;
            Ok(())
        })
    }

    pub fn set_user_totp_enabled(&self, username: &str, enabled: bool, secret: &str) -> Result<()> {
        let uname = username.trim().to_ascii_lowercase();
        let enc = if enabled && !secret.is_empty() {
            encrypt_user_secret(self, &format!("user_totp:{uname}"), secret)?
        } else {
            String::new()
        };
        let en_i = enabled as i64;
        let now = now_ts();
        self.with_client(move |c| {
            c.execute(
                "UPDATE users SET totp_enabled = $1, totp_secret = $2, totp_pending_secret = '', updated_at = $3 WHERE lower(username) = $4",
                &[&en_i, &enc, &now, &uname],
            )
            .map_err(|e| anyhow!("{e}"))?;
            Ok(())
        })
    }

    pub fn update_user_last_login(&self, username: &str) {
        let uname = username.trim().to_ascii_lowercase();
        let now = now_ts();
        let _ = self.with_client(move |c| {
            c.execute(
                "UPDATE users SET last_login_at = $1, updated_at = $1 WHERE lower(username) = $2",
                &[&now, &uname],
            )
            .map_err(|e| anyhow!("{e}"))?;
            Ok(())
        });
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
        let role_opt = role.map(normalize_role).transpose()?.map(String::from);
        let display_opt = display_name.map(|d| d.trim().chars().take(80).collect::<String>());
        let pw_opt = password_hash.map(str::to_string);
        let now = now_ts();
        let u_c = uname.clone();
        let revoke_sessions = self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            // Lock all active roots first so concurrent promotions/demotions cannot race.
            let locked_roots = tx
                .query(
                    "SELECT lower(username) FROM users WHERE role = 'root' AND disabled = 0 ORDER BY lower(username) FOR UPDATE",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let row = tx
                .query_opt(
                    "SELECT role, disabled, display_name FROM users WHERE lower(username) = $1 FOR UPDATE",
                    &[&u_c],
                )
                .map_err(|e| anyhow!("{e}"))?
                .ok_or_else(|| anyhow!("User not found"))?;
            let cur_role: String = row.get(0);
            let cur_disabled: i64 = row.get(1);
            let cur_display: String = row.get(2);
            let next_role = role_opt.unwrap_or_else(|| cur_role.clone());
            let next_disabled = disabled.unwrap_or(cur_disabled != 0);
            let was_active_root = cur_role == ROLE_ROOT && cur_disabled == 0;
            let stays_active_root = next_role == ROLE_ROOT && !next_disabled;
            if was_active_root && !stays_active_root && locked_roots.len() <= 1 {
                return Err(anyhow!(
                    "Cannot demote or disable the last active root user"
                ));
            }
            let next_display = display_opt.unwrap_or(cur_display);
            let dis_i = next_disabled as i64;
            tx.execute(
                "UPDATE users SET display_name = $1, role = $2, disabled = $3, updated_at = $4 WHERE lower(username) = $5",
                &[&next_display, &next_role, &dis_i, &now, &u_c],
            )
            .map_err(|e| anyhow!("{e}"))?;
            if let Some(ref hash) = pw_opt {
                tx.execute(
                    "UPDATE users SET password_hash = $1, updated_at = $2 WHERE lower(username) = $3",
                    &[hash, &now, &u_c],
                )
                .map_err(|e| anyhow!("{e}"))?;
            }
            if reset_totp {
                tx.execute(
                    "UPDATE users SET totp_enabled = 0, totp_secret = '', totp_pending_secret = '', updated_at = $1 WHERE lower(username) = $2",
                    &[&now, &u_c],
                )
                .map_err(|e| anyhow!("{e}"))?;
            }
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(next_disabled || pw_opt.is_some() || reset_totp || (was_active_root && !stays_active_root))
        })?;
        if revoke_sessions {
            self.revoke_all_sessions_for_user(&uname);
        }
        self.get_user_public(&uname)
            .ok_or_else(|| anyhow!("User not found"))
    }

    pub fn delete_user(&self, username: &str) -> Result<bool> {
        let uname = username.trim().to_ascii_lowercase();
        let deleted = self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("{e}"))?;
            let locked_roots = tx
                .query(
                    "SELECT lower(username) FROM users WHERE role = 'root' AND disabled = 0 ORDER BY lower(username) FOR UPDATE",
                    &[],
                )
                .map_err(|e| anyhow!("{e}"))?;
            let row = tx
                .query_opt(
                    "SELECT role, disabled FROM users WHERE lower(username) = $1 FOR UPDATE",
                    &[&uname],
                )
                .map_err(|e| anyhow!("{e}"))?
                .ok_or_else(|| anyhow!("User not found"))?;
            let cur_role: String = row.get(0);
            let cur_disabled: i64 = row.get(1);
            let is_active_root = cur_role == ROLE_ROOT && cur_disabled == 0;
            if is_active_root && locked_roots.len() <= 1 {
                return Err(anyhow!("Cannot delete the last active root user"));
            }
            tx.execute("DELETE FROM sessions WHERE lower(username) = $1", &[&uname])
                .map_err(|e| anyhow!("{e}"))?;
            tx.execute("DELETE FROM passkeys WHERE lower(username) = $1", &[&uname])
                .map_err(|e| anyhow!("{e}"))?;
            let n = tx
                .execute("DELETE FROM users WHERE lower(username) = $1", &[&uname])
                .map_err(|e| anyhow!("{e}"))?;
            tx.commit().map_err(|e| anyhow!("{e}"))?;
            Ok(n > 0)
        })?;
        if deleted {
            self.invalidate_session_cache(None);
        }
        Ok(deleted)
    }

    pub fn revoke_all_sessions_for_user(&self, username: &str) -> usize {
        let uname = username.trim().to_ascii_lowercase();
        let changed = self
            .with_client(move |c| {
                let n = c
                    .execute(
                        "UPDATE sessions SET revoked = 1 WHERE lower(username) = $1 AND revoked = 0",
                        &[&uname],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(n as usize)
            })
            .unwrap_or(0);
        if changed > 0 {
            self.invalidate_session_cache(None);
        }
        changed
    }
}
