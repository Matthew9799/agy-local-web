use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use serde_json::Value;
use sha2::Sha256;

use super::Database;

const ENC_PREFIX_V1: &str = "enc:v1:";
const ENC_PREFIX_V2: &str = "enc:v2:";

fn is_encrypted_setting_key(key: &str) -> bool {
    matches!(
        key,
        "llm_connection"
            | "llm_profiles"
            | "gemini_api_key"
            | "mcp_registry"
            | "totp_secret"
            | "totp_pending_secret"
            | "vapid_keys"
            | "push_subscriptions"
    ) || key.starts_with("user_totp:")
        || key.starts_with("user_totp_pending:")
}

pub(super) fn encrypt_user_secret(db: &Database, aad_key: &str, plaintext: &str) -> Result<String> {
    encrypt_setting_value(db, aad_key, plaintext)
}

pub(super) fn decrypt_user_secret(db: &Database, aad_key: &str, raw: String) -> Option<String> {
    decrypt_setting_value(db, aad_key, raw)
}

fn derive_settings_cipher(db: &Database) -> Option<Aes256Gcm> {
    let secret = crate::auth::get_secret(db);
    let hk = Hkdf::<Sha256>::new(None, &secret);
    let mut okm = [0u8; 32];
    hk.expand(b"agy-settings-enc-v1", &mut okm).ok()?;
    Aes256Gcm::new_from_slice(&okm).ok()
}

fn encrypt_setting_value(db: &Database, key: &str, plaintext: &str) -> Result<String> {
    if !is_encrypted_setting_key(key) {
        return Ok(plaintext.to_string());
    }
    let cipher = derive_settings_cipher(db)
        .ok_or_else(|| anyhow!("failed to derive settings encryption key"))?;
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ct = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext.as_bytes(),
                aad: key.as_bytes(),
            },
        )
        .map_err(|_| anyhow!("failed to encrypt setting({key})"))?;
    let mut buf = Vec::with_capacity(12 + ct.len());
    buf.extend_from_slice(&nonce_bytes);
    buf.extend_from_slice(&ct);
    Ok(format!("{ENC_PREFIX_V2}{}", B64.encode(buf)))
}

fn decrypt_setting_value(db: &Database, key: &str, raw: String) -> Option<String> {
    if let Some(b64) = raw.strip_prefix(ENC_PREFIX_V2) {
        let blob = B64.decode(b64.as_bytes()).ok()?;
        if blob.len() < 12 + 16 {
            return None;
        }
        let cipher = derive_settings_cipher(db)?;
        let nonce = Nonce::from_slice(&blob[..12]);
        let pt = cipher
            .decrypt(
                nonce,
                Payload {
                    msg: &blob[12..],
                    aad: key.as_bytes(),
                },
            )
            .ok()?;
        return String::from_utf8(pt).ok();
    }
    if let Some(b64) = raw.strip_prefix(ENC_PREFIX_V1) {
        let blob = B64.decode(b64.as_bytes()).ok()?;
        if blob.len() < 12 + 16 {
            return None;
        }
        let cipher = derive_settings_cipher(db)?;
        let nonce = Nonce::from_slice(&blob[..12]);
        let pt = cipher.decrypt(nonce, &blob[12..]).ok()?;
        tracing::warn!(key = %key, "read legacy enc:v1 setting without AAD; re-save to upgrade to enc:v2");
        return String::from_utf8(pt).ok();
    }
    Some(raw)
}

impl Database {
    pub fn get_setting(&self, key: &str) -> Option<Value> {
        let k = key.to_string();
        let raw: String = self
            .with_client(move |c| {
                let row = c
                    .query_opt("SELECT value FROM settings WHERE key = $1", &[&k])
                    .map_err(|e| anyhow!("pg get_setting: {e}"))?;
                Ok(row.and_then(|r| r.try_get::<_, String>(0).ok()))
            })
            .ok()??;
        let dec = decrypt_setting_value(self, key, raw)?;
        serde_json::from_str(&dec).ok().or(Some(Value::String(dec)))
    }

    pub fn set_setting(&self, key: &str, value: &Value) -> Result<()> {
        let serialized = serde_json::to_string(value)?;
        let stored = encrypt_setting_value(self, key, &serialized)?;
        let k = key.to_string();
        let stored_c = stored.clone();
        let key_c = key.to_string();
        self.with_client(move |c| {
            c.execute(
                "INSERT INTO settings (key, value) VALUES ($1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&k, &stored_c],
            )
            .map_err(|e| anyhow!("pg set_setting({key_c}): {e}"))?;
            let read_back: Option<String> = c
                .query_opt("SELECT value FROM settings WHERE key = $1", &[&k])
                .map_err(|e| anyhow!("pg set_setting verify({key_c}): {e}"))?
                .and_then(|r| r.try_get(0).ok());
            if read_back.as_deref() != Some(stored_c.as_str()) {
                return Err(anyhow!(
                    "set_setting({key_c}) read-back mismatch: write did not persist"
                ));
            }
            Ok(())
        })?;
        if key == "llm_connection" {
            crate::config::invalidate_config_cache();
        }
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        let k = key.to_string();
        self.with_client(move |c| {
            c.execute("DELETE FROM settings WHERE key = $1", &[&k])
                .map_err(|e| anyhow!("pg delete_setting: {e}"))?;
            Ok(())
        })?;
        if key == "llm_connection" {
            crate::config::invalidate_config_cache();
        }
        Ok(())
    }

    /// Atomically advance a monotonic TOTP step counter inside a row-locked
    /// Postgres transaction so concurrent 2FA logins cannot clobber each other.
    /// Returns `Ok(true)` if `cand_step` was strictly greater than the persisted step.
    pub(crate) fn advance_totp_step(&self, tag_short: &str, cand_step: i64) -> Result<bool> {
        let tag = tag_short.to_string();
        self.with_client(move |c| {
            let mut tx = c.transaction().map_err(|e| anyhow!("pg totp tx: {e}"))?;
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('totp_last_step', '{}') ON CONFLICT (key) DO NOTHING",
                &[],
            )
            .map_err(|e| anyhow!("pg totp seed: {e}"))?;
            let raw: String = tx
                .query_one(
                    "SELECT value FROM settings WHERE key = 'totp_last_step' FOR UPDATE",
                    &[],
                )
                .map_err(|e| anyhow!("pg totp lock: {e}"))?
                .get(0);
            let mut obj = serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let cur = obj.get(&tag).and_then(|v| v.as_i64()).unwrap_or(-1);
            if cand_step <= cur {
                tx.commit().map_err(|e| anyhow!("pg totp commit: {e}"))?;
                return Ok(false);
            }
            obj.insert(tag, Value::from(cand_step));
            let serialized = serde_json::to_string(&Value::Object(obj))?;
            tx.execute(
                "UPDATE settings SET value = $1 WHERE key = 'totp_last_step'",
                &[&serialized],
            )
            .map_err(|e| anyhow!("pg totp update: {e}"))?;
            tx.commit().map_err(|e| anyhow!("pg totp commit: {e}"))?;
            Ok(true)
        })
    }
}
