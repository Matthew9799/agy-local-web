use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::params;
use serde_json::{json, Value};

use super::row_map::{row_to_map, row_to_object, row_to_passkey};
use super::{now_ts, Database, SessionCacheEntry};
use crate::auth::{SESSION_IDLE_TIMEOUT_SECONDS, SESSION_TOUCH_WRITE_SECS};

impl Database {
    pub fn invalidate_session_cache(&self, session_id: Option<&str>) {
        let mut cache = self.session_cache();
        match session_id {
            Some(sid) => {
                cache.remove(sid);
            }
            None => cache.clear(),
        }
    }

    pub fn create_session(
        &self,
        sid: &str,
        username: &str,
        ip: &str,
        ua: &str,
        expires_at: f64,
    ) -> Result<()> {
        let now = now_ts();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO sessions (id, username, ip, user_agent, created_at, last_seen, expires_at, revoked) VALUES (?1,?2,?3,?4,?5,?6,?7,0)",
            params![
                sid,
                username,
                ip,
                &ua.chars().take(240).collect::<String>(),
                now,
                now,
                expires_at
            ],
        )?;
        Ok(())
    }

    pub fn touch_session(&self, sid: &str) -> Option<Value> {
        let now = now_ts();
        {
            let mut cache = self.session_cache();
            if let Some(entry) = cache.get(sid) {
                if entry.cached_at.elapsed().as_secs_f64() < 30.0 {
                    return match &entry.val {
                        Some(val) => {
                            if val["expires_at"].as_f64().unwrap_or(0.0) < now {
                                cache.remove(sid);
                                None
                            } else {
                                Some(val.clone())
                            }
                        }
                        None => None,
                    };
                }
            }
        }
        let val = {
            let conn = self.conn();
            let row = conn
                .query_row(
                    "SELECT * FROM sessions WHERE id = ?1",
                    params![sid],
                    row_to_map,
                )
                .ok()?;
            let v = Value::Object(row);
            let revoked = v["revoked"].as_i64().unwrap_or(0) != 0;
            let exp = v["expires_at"].as_f64().unwrap_or(0.0);
            // Review fix v5.5.9 P1-2: enforce an idle timeout on top of the
            // absolute expiry, so a leaked token stops working once the
            // session has been unused for SESSION_IDLE_TIMEOUT_SECONDS even
            // when the absolute 7-day expiry has not been reached.
            let last_seen = v["last_seen"].as_f64().unwrap_or(0.0);
            let idle_expired =
                last_seen > 0.0 && now - last_seen > SESSION_IDLE_TIMEOUT_SECONDS as f64;
            let mut cache = self.session_cache();
            if cache.len() >= 2048 && !cache.contains_key(sid) {
                cache.retain(|_, e| e.cached_at.elapsed().as_secs_f64() < 60.0);
            }
            if revoked || exp < now || idle_expired {
                cache.insert(
                    sid.to_string(),
                    SessionCacheEntry {
                        cached_at: Instant::now(),
                        val: None,
                        last_touch: Instant::now(),
                    },
                );
                return None;
            }
            // Review fix v5.5.9 P1-3 (mitigation): throttle persisted
            // last_seen writes so an active tab does not turn every
            // authenticated request into a SQLite UPDATE on the shared
            // connection mutex. The cached row's expiry is still authoritative.
            let prev_last_touch = cache.get(sid).map(|e| e.last_touch);
            let should_touch = prev_last_touch
                .map(|t| t.elapsed() >= Duration::from_secs(SESSION_TOUCH_WRITE_SECS))
                .unwrap_or(true);
            let new_last_touch = if should_touch {
                let _ = conn.execute(
                    "UPDATE sessions SET last_seen = ?1 WHERE id = ?2",
                    params![now, sid],
                );
                Instant::now()
            } else {
                prev_last_touch.unwrap_or_else(Instant::now)
            };
            cache.insert(
                sid.to_string(),
                SessionCacheEntry {
                    cached_at: Instant::now(),
                    val: Some(v.clone()),
                    last_touch: new_last_touch,
                },
            );
            v
        };
        Some(val)
    }

    pub fn list_sessions(&self, username: &str) -> Vec<Value> {
        let now = now_ts();
        let idle_cutoff = now - SESSION_IDLE_TIMEOUT_SECONDS as f64;
        let conn = self.conn();
        let mut stmt = match conn.prepare(
            "SELECT id, username, ip, user_agent, created_at, last_seen, expires_at FROM sessions WHERE username = ?1 AND revoked = 0 AND expires_at > ?2 AND last_seen >= ?3 ORDER BY last_seen DESC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![username, now, idle_cutoff], row_to_object)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn revoke_session(&self, sid: &str) -> bool {
        let conn = self.conn();
        let changed = conn
            .execute(
                "UPDATE sessions SET revoked = 1 WHERE id = ?1",
                params![sid],
            )
            .unwrap_or(0);
        self.invalidate_session_cache(Some(sid));
        changed > 0
    }

    pub fn revoke_session_for_user(&self, sid: &str, username: &str) -> bool {
        let conn = self.conn();
        let changed = conn
            .execute(
                "UPDATE sessions SET revoked = 1 WHERE id = ?1 AND username = ?2",
                params![sid, username],
            )
            .unwrap_or(0);
        if changed > 0 {
            self.invalidate_session_cache(Some(sid));
        }
        changed > 0
    }

    pub fn revoke_other_sessions(&self, username: &str, keep_sid: &str) -> usize {
        let conn = self.conn();
        let changed = conn
            .execute(
                "UPDATE sessions SET revoked = 1 WHERE username = ?1 AND id != ?2 AND revoked = 0",
                params![username, keep_sid],
            )
            .unwrap_or(0);
        self.invalidate_session_cache(None);
        changed
    }

    pub fn prune_expired_sessions(&self) {
        let now = now_ts();
        let conn = self.conn();
        let _ = conn.execute(
            "DELETE FROM sessions WHERE expires_at < ?1 OR revoked = 1",
            params![now - 86400.0],
        );
    }

    pub fn prune_session_cache(&self) {
        let mut cache = self.session_cache();
        cache.retain(|_, e| e.cached_at.elapsed().as_secs_f64() < 60.0);
    }

    pub fn add_passkey(
        &self,
        cred_id: &str,
        username: &str,
        name: &str,
        public_key: &str,
        sign_count: u64,
        transports: &[String],
    ) -> Result<Value> {
        let now = now_ts();
        let tj = serde_json::to_string(transports)?;
        let clean_name = if name.trim().is_empty() {
            "Passkey"
        } else {
            name.trim()
        };
        let conn = self.conn();
        conn.execute(
            "INSERT INTO passkeys (id, username, name, public_key, sign_count, transports_json, created_at, last_used_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
            params![cred_id, username, clean_name, public_key, sign_count as i64, tj, now],
        )?;
        Ok(conn
            .query_row(
                "SELECT * FROM passkeys WHERE id = ?1",
                params![cred_id],
                row_to_passkey,
            )
            .unwrap_or_else(|_| json!({"id": cred_id})))
    }

    pub fn get_passkey(&self, cred_id: &str) -> Option<Value> {
        let conn = self.conn();
        conn.query_row(
            "SELECT * FROM passkeys WHERE id = ?1",
            params![cred_id],
            row_to_passkey,
        )
        .ok()
    }

    pub fn list_passkeys(&self, username: &str) -> Vec<Value> {
        let conn = self.conn();
        let Ok(mut stmt) =
            conn.prepare("SELECT * FROM passkeys WHERE username = ?1 ORDER BY created_at DESC")
        else {
            return Vec::new();
        };
        stmt.query_map(params![username], row_to_passkey)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn update_passkey_usage(&self, cred_id: &str, sign_count: i64) -> Result<bool> {
        if sign_count < 0 {
            anyhow::bail!("negative passkey sign_count");
        }
        let conn = self.conn();
        let changed = conn
            .execute(
                "UPDATE passkeys SET sign_count = ?1, last_used_at = ?2 WHERE id = ?3 AND ((?1 = 0 AND sign_count = 0) OR sign_count < ?1)",
                params![sign_count, now_ts(), cred_id],
            )
            .inspect_err(|e| {
                tracing::error!(cred_id, error = %e, "failed to update passkey sign_count");
            })?;
        Ok(changed > 0)
    }

    pub fn delete_passkey(&self, cred_id: &str) -> bool {
        let conn = self.conn();
        conn.execute("DELETE FROM passkeys WHERE id = ?1", params![cred_id])
            .unwrap_or(0)
            > 0
    }

    pub fn delete_passkey_for_user(&self, cred_id: &str, username: &str) -> bool {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM passkeys WHERE id = ?1 AND username = ?2",
            params![cred_id, username],
        )
        .unwrap_or(0)
            > 0
    }
}
