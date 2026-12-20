use aes_gcm::aead::{Aead, KeyInit, Payload};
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

const ENC_PREFIX_V1: &str = "enc:v1:";
const ENC_PREFIX_V2: &str = "enc:v2:";

fn is_encrypted_setting_key(key: &str) -> bool {
    matches!(
        key,
        "llm_connection"
            | "llm_profiles"
            | "gemini_api_key"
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
        .ok_or_else(|| anyhow::anyhow!("failed to derive settings encryption key"))?;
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
        .map_err(|_| anyhow::anyhow!("failed to encrypt setting({key})"))?;
    let mut buf = Vec::with_capacity(12 + ct.len());
    buf.extend_from_slice(&nonce_bytes);
    buf.extend_from_slice(&ct);
    Ok(format!("{ENC_PREFIX_V2}{}", B64.encode(buf)))
}

fn decrypt_setting_value(db: &Database, key: &str, raw: String) -> Option<String> {
    if let Some(b64) = raw.strip_prefix(ENC_PREFIX_V2) {
        let blob = match B64.decode(b64.as_bytes()) {
            Ok(b) => b,
            Err(e) => {
                tracing::error!(setting = key, error = %e, "failed to base64-decode enc:v2 setting");
                return None;
            }
        };
        if blob.len() < 12 + 16 {
            tracing::error!(
                setting = key,
                len = blob.len(),
                "truncated enc:v2 setting blob"
            );
            return None;
        }
        let Some(cipher) = derive_settings_cipher(db) else {
            tracing::error!(
                setting = key,
                "failed to derive settings cipher for enc:v2 decrypt"
            );
            return None;
        };
        let nonce = Nonce::from_slice(&blob[..12]);
        let pt = match cipher.decrypt(
            nonce,
            Payload {
                msg: &blob[12..],
                aad: key.as_bytes(),
            },
        ) {
            Ok(p) => p,
            Err(_) => {
                tracing::error!(setting = key, "failed to decrypt enc:v2 setting (wrong key, tampered ciphertext, or AAD mismatch)");
                return None;
            }
        };
        return match String::from_utf8(pt) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!(setting = key, error = %e, "decrypted enc:v2 setting is not valid UTF-8");
                None
            }
        };
    }
    if let Some(b64) = raw.strip_prefix(ENC_PREFIX_V1) {
        let blob = match B64.decode(b64.as_bytes()) {
            Ok(b) => b,
            Err(e) => {
                tracing::error!(setting = key, error = %e, "failed to base64-decode enc:v1 setting");
                return None;
            }
        };
        if blob.len() < 12 + 16 {
            tracing::error!(
                setting = key,
                len = blob.len(),
                "truncated enc:v1 setting blob"
            );
            return None;
        }
        let Some(cipher) = derive_settings_cipher(db) else {
            tracing::error!(
                setting = key,
                "failed to derive settings cipher for enc:v1 decrypt"
            );
            return None;
        };
        let nonce = Nonce::from_slice(&blob[..12]);
        let pt = match cipher.decrypt(nonce, &blob[12..]) {
            Ok(p) => p,
            Err(_) => {
                tracing::error!(
                    setting = key,
                    "failed to decrypt enc:v1 setting (wrong key or tampered ciphertext)"
                );
                return None;
            }
        };
        return match String::from_utf8(pt) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!(setting = key, error = %e, "decrypted enc:v1 setting is not valid UTF-8");
                None
            }
        };
    }
    // Legacy plaintext row — still readable so upgrades stay seamless.
    Some(raw)
}

impl Database {
    pub fn get_setting(&self, key: &str) -> Option<Value> {
        let raw: String = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .ok()?
        };
        let dec = decrypt_setting_value(self, key, raw)?;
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
