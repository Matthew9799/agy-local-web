use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::Value;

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
        let sid_s = sid.to_string();
        let user_s = username.to_string();
        let ip_s = ip.to_string();
        let ua_s: String = ua.chars().take(240).collect();
        self.with_client(move |c| {
            c.execute(
                "INSERT INTO sessions (id, username, ip, user_agent, created_at, last_seen, expires_at, revoked)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,0)",
                &[&sid_s, &user_s, &ip_s, &ua_s, &now, &now, &expires_at],
            )
            .map_err(|e| anyhow!("pg create_session: {e}"))?;
            Ok(())
        })
    }

    pub fn touch_session(&self, sid: &str) -> Option<Value> {
        let now = now_ts();
        {
            let mut cache = self.session_cache();
            if let Some(entry) = cache.get(sid) {
                if entry.cached_at.elapsed().as_secs_f64() < 30.0 {
                    return match &entry.val {
                        Some(val) => {
                            let expired = val["expires_at"].as_f64().unwrap_or(0.0) < now;
                            let last_seen = val["last_seen"].as_f64().unwrap_or(now);
                            let idle_expired =
                                now - last_seen > crate::auth::SESSION_IDLE_TIMEOUT_SECONDS as f64;
                            if expired || idle_expired {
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
        let sid_s = sid.to_string();
        let row = self
            .with_client(move |c| {
                let r = c
                    .query_opt("SELECT * FROM sessions WHERE id = $1", &[&sid_s])
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(r.map(|row| row_to_map(&row)))
            })
            .ok()??;
        let v = Value::Object(row);
        let revoked = v["revoked"].as_i64().unwrap_or(0) != 0;
        let exp = v["expires_at"].as_f64().unwrap_or(0.0);
        let last_seen = v["last_seen"].as_f64().unwrap_or(0.0);
        let idle_expired = last_seen > 0.0 && now - last_seen > SESSION_IDLE_TIMEOUT_SECONDS as f64;
        let should_touch = {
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
            let prev_last_touch = cache.get(sid).map(|e| e.last_touch);
            let st = prev_last_touch
                .map(|t| t.elapsed() >= Duration::from_secs(SESSION_TOUCH_WRITE_SECS))
                .unwrap_or(true);
            let new_last_touch = if st {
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
            st
        };
        if should_touch {
            let sid_t = sid.to_string();
            let _ = self.with_client(move |c| {
                c.execute(
                    "UPDATE sessions SET last_seen = $1 WHERE id = $2",
                    &[&now, &sid_t],
                )
                .map_err(|e| anyhow!("{e}"))?;
                Ok(())
            });
        }
        Some(v)
    }

    pub fn list_sessions(&self, username: &str) -> Vec<Value> {
        let now = now_ts();
        let idle_cutoff = now - SESSION_IDLE_TIMEOUT_SECONDS as f64;
        let u = username.to_string();
        self.with_client(move |c| {
            let rows = c
                .query(
                    "SELECT id, username, ip, user_agent, created_at, last_seen, expires_at
                     FROM sessions
                     WHERE username = $1 AND revoked = 0 AND expires_at > $2 AND last_seen >= $3
                     ORDER BY last_seen DESC",
                    &[&u, &now, &idle_cutoff],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_object).collect())
        })
        .unwrap_or_default()
    }

    pub fn revoke_session(&self, sid: &str) -> bool {
        let s = sid.to_string();
        let changed = self
            .with_client(move |c| {
                c.execute("UPDATE sessions SET revoked = 1 WHERE id = $1", &[&s])
                    .map_err(|e| anyhow!("{e}"))
            })
            .unwrap_or(0);
        self.invalidate_session_cache(Some(sid));
        changed > 0
    }

    pub fn revoke_session_for_user(&self, sid: &str, username: &str) -> bool {
        let s = sid.to_string();
        let u = username.to_string();
        let changed = self
            .with_client(move |c| {
                c.execute(
                    "UPDATE sessions SET revoked = 1 WHERE id = $1 AND username = $2",
                    &[&s, &u],
                )
                .map_err(|e| anyhow!("{e}"))
            })
            .unwrap_or(0);
        if changed > 0 {
            self.invalidate_session_cache(Some(sid));
        }
        changed > 0
    }

    pub fn revoke_other_sessions(&self, username: &str, keep_sid: &str) -> usize {
        let u = username.to_string();
        let k = keep_sid.to_string();
        let changed = self
            .with_client(move |c| {
                let n = c
                    .execute(
                        "UPDATE sessions SET revoked = 1 WHERE username = $1 AND id != $2 AND revoked = 0",
                        &[&u, &k],
                    )
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(n as usize)
            })
            .unwrap_or(0);
        self.invalidate_session_cache(None);
        changed
    }

    pub fn prune_expired_sessions(&self) {
        let cutoff = now_ts() - 86400.0;
        let _ = self.with_client(move |c| {
            c.execute(
                "DELETE FROM sessions WHERE expires_at < $1 OR revoked = 1",
                &[&cutoff],
            )
            .map_err(|e| anyhow!("{e}"))?;
            Ok(())
        });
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
            "Passkey".to_string()
        } else {
            name.trim().to_string()
        };
        let cid = cred_id.to_string();
        let u = username.to_string();
        let pk = public_key.to_string();
        let sc = sign_count as i64;
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO passkeys (id, username, name, public_key, sign_count, transports_json, created_at, last_used_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, NULL)
                     RETURNING *",
                    &[&cid, &u, &clean_name, &pk, &sc, &tj, &now],
                )
                .map_err(|e| anyhow!("pg add_passkey: {e}"))?;
            Ok(row_to_passkey(&row))
        })
    }

    pub fn get_passkey(&self, cred_id: &str) -> Option<Value> {
        let cid = cred_id.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM passkeys WHERE id = $1", &[&cid])
                .map_err(|e| anyhow!("{e}"))?;
            Ok(row.map(|r| row_to_passkey(&r)))
        })
        .ok()
        .flatten()
    }

    pub fn list_passkeys(&self, username: &str) -> Vec<Value> {
        let u = username.to_string();
        self.with_client(move |c| {
            let rows = c
                .query(
                    "SELECT * FROM passkeys WHERE username = $1 ORDER BY created_at DESC",
                    &[&u],
                )
                .map_err(|e| anyhow!("{e}"))?;
            Ok(rows.iter().map(row_to_passkey).collect())
        })
        .unwrap_or_default()
    }

    pub fn update_passkey_usage(&self, cred_id: &str, sign_count: i64) -> Result<bool> {
        if sign_count < 0 {
            anyhow::bail!("negative passkey sign_count");
        }
        let cid = cred_id.to_string();
        let now = now_ts();
        let changed = self.with_client(move |c| {
            c.execute(
                "UPDATE passkeys SET sign_count = $1, last_used_at = $2
                 WHERE id = $3 AND (($1::BIGINT = 0 AND sign_count = 0) OR sign_count < $1::BIGINT)",
                &[&sign_count, &now, &cid],
            )
            .map_err(|e| anyhow!("pg update_passkey_usage: {e}"))
        })?;
        Ok(changed > 0)
    }

    pub fn delete_passkey(&self, cred_id: &str) -> bool {
        let cid = cred_id.to_string();
        self.with_client(move |c| {
            c.execute("DELETE FROM passkeys WHERE id = $1", &[&cid])
                .map_err(|e| anyhow!("{e}"))
        })
        .unwrap_or(0)
            > 0
    }

    pub fn delete_passkey_for_user(&self, cred_id: &str, username: &str) -> bool {
        let cid = cred_id.to_string();
        let u = username.to_string();
        self.with_client(move |c| {
            c.execute(
                "DELETE FROM passkeys WHERE id = $1 AND username = $2",
                &[&cid, &u],
            )
            .map_err(|e| anyhow!("{e}"))
        })
        .unwrap_or(0)
            > 0
    }
}
