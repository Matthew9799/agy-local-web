use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::Result;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use rusqlite::params;
use serde_json::Value;
use sha2::Sha256;

use super::Database;

const ENC_PREFIX: &str = "enc:v1:";

fn is_encrypted_setting_key(key: &str) -> bool {
    matches!(
        key,
        "llm_connection"
            | "llm_profiles"
            | "gemini_api_key"
            | "totp_secret"
            | "totp_pending_secret"
    )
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
        .ok_or_else(|| anyhow::anyhow!("failed to derive settings encryption key"))?;
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ct = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|_| anyhow::anyhow!("failed to encrypt setting({key})"))?;
    let mut buf = Vec::with_capacity(12 + ct.len());
    buf.extend_from_slice(&nonce_bytes);
    buf.extend_from_slice(&ct);
    Ok(format!("{ENC_PREFIX}{}", B64.encode(buf)))
}

fn decrypt_setting_value(db: &Database, raw: String) -> Option<String> {
    let Some(b64) = raw.strip_prefix(ENC_PREFIX) else {
        // Legacy plaintext row — still readable so upgrades stay seamless.
        return Some(raw);
    };
    let blob = B64.decode(b64.as_bytes()).ok()?;
    if blob.len() < 12 + 16 {
        return None;
    }
    let cipher = derive_settings_cipher(db)?;
    let nonce = Nonce::from_slice(&blob[..12]);
    let pt = cipher.decrypt(nonce, &blob[12..]).ok()?;
    String::from_utf8(pt).ok()
}

impl Database {
    pub fn get_setting(&self, key: &str) -> Option<Value> {
        let raw: String = {
            let conn = self.conn();
            conn.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .ok()?
        };
        let dec = decrypt_setting_value(self, raw)?;
        serde_json::from_str(&dec).ok().or(Some(Value::String(dec)))
    }

    pub fn set_setting(&self, key: &str, value: &Value) -> Result<()> {
        let serialized = serde_json::to_string(value)?;
        let stored = encrypt_setting_value(self, key, &serialized)?;
        {
            let conn = self.conn();
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params![key, stored],
            )?;
            // Verify the write is durable by reading it back. On a corrupt
            // database the INSERT may appear to succeed (WAL write) while
            // the row is not actually persisted, or the write may fail
            // with "database disk image is malformed". Read-back catches
            // both: a mismatch means the save did not take effect.
            let read_back: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .ok();
            if read_back.as_deref() != Some(stored.as_str()) {
                return Err(anyhow::anyhow!(
                    "set_setting({key}) read-back mismatch: write did not persist"
                ));
            }
        }
        if key == "llm_connection" {
            crate::config::invalidate_config_cache();
        }
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        {
            let conn = self.conn();
            conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        }
        if key == "llm_connection" {
            crate::config::invalidate_config_cache();
        }
        Ok(())
    }
}
