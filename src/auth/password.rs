use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64U};
use base64::Engine;
use rand_core::{OsRng, RngCore};
use serde_json::Value;
use sha2::Sha256;

use super::constant_time_eq;
use crate::db::Database;
use crate::util::lock_unpoison;

const PBKDF2_ITERATIONS: u32 = 600_000;

static CACHED_SECRET: OnceLock<Mutex<Option<Vec<u8>>>> = OnceLock::new();

pub(super) fn clear_secret_cache() {
    if let Some(c) = CACHED_SECRET.get() {
        *lock_unpoison(c) = None;
    }
}

fn dummy_pbkdf2(password: &str) {
    let mut dummy_dk = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(
        password.as_bytes(),
        b"agy-dummy-salt-01",
        PBKDF2_ITERATIONS,
        &mut dummy_dk,
    );
}

fn verify_pbkdf2_stored(stored: &str, password: &str) -> bool {
    if stored.starts_with("pbkdf2_sha256:") || stored.starts_with("pbkdf2_sha256$") {
        let sep = if stored.starts_with("pbkdf2_sha256:") {
            ':'
        } else {
            '$'
        };
        let parts: Vec<&str> = stored.splitn(4, sep).collect();
        if parts.len() != 4 {
            dummy_pbkdf2(password);
            return false;
        }
        let Ok(iters) = parts[1].parse::<u32>() else {
            dummy_pbkdf2(password);
            return false;
        };
        if !(10_000..=5_000_000).contains(&iters) {
            dummy_pbkdf2(password);
            return false;
        }
        let Ok(salt) = B64.decode(parts[2].as_bytes()) else {
            dummy_pbkdf2(password);
            return false;
        };
        let Ok(expected_dk) = B64.decode(parts[3].as_bytes()) else {
            dummy_pbkdf2(password);
            return false;
        };
        if salt.len() < 16 || expected_dk.len() != 32 {
            dummy_pbkdf2(password);
            return false;
        }
        let mut actual_dk = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iters, &mut actual_dk);
        return constant_time_eq(&actual_dk, &expected_dk);
    }
    dummy_pbkdf2(password);
    false
}

fn write_secret_file_0600(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(content.as_bytes())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)
    }
}

pub(crate) fn get_secret(db: &Database) -> Vec<u8> {
    let lock = CACHED_SECRET.get_or_init(|| Mutex::new(None));
    let mut guard = lock_unpoison(lock);
    if let Some(ref sec) = *guard {
        return sec.clone();
    }
    let env_sec = std::env::var("AGY_WEB_SECRET")
        .unwrap_or_default()
        .trim()
        .to_string();
    let bytes = if !env_sec.is_empty() {
        if env_sec.len() < 32 {
            tracing::warn!(
                len = env_sec.len(),
                "AGY_WEB_SECRET is shorter than 32 bytes; use a longer random secret"
            );
        }
        env_sec.into_bytes()
    } else {
        let sec_path = db.db_dir().join(".agy_web_secret");
        let existing = std::fs::read_to_string(&sec_path)
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if !existing.is_empty() {
            existing.into_bytes()
        } else {
            let mut raw = [0u8; 32];
            OsRng.fill_bytes(&mut raw);
            let hex_sec = hex::encode(raw);
            if let Err(e) = write_secret_file_0600(&sec_path, &hex_sec) {
                tracing::error!(
                    path = %sec_path.display(),
                    error = %e,
                    "failed to persist generated web secret file"
                );
                panic!(
                    "failed to persist generated web secret to {}: {e}",
                    sec_path.display()
                );
            }
            hex_sec.into_bytes()
        }
    };
    *guard = Some(bytes.clone());
    bytes
}

pub fn get_default_username() -> String {
    let u = std::env::var("AGY_WEB_USERNAME").unwrap_or_else(|_| "admin".to_string());
    let t = u.trim();
    if t.is_empty() {
        "admin".to_string()
    } else {
        t.to_string()
    }
}

fn get_credentials(db: &Database) -> (String, String) {
    let user = get_default_username();
    if let Some(Value::String(s)) = db.get_setting("password_hash") {
        if !s.is_empty() {
            return (user, s);
        }
    }
    let env_hash = std::env::var("AGY_WEB_PASSWORD_HASH")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !env_hash.is_empty() {
        return (user, env_hash);
    }
    let env_plain = std::env::var("AGY_WEB_PASSWORD")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !env_plain.is_empty() {
        let hashed = hash_password(&env_plain);
        match db.set_setting("password_hash", &Value::String(hashed.clone())) {
            Ok(()) => {
                tracing::info!("plaintext AGY_WEB_PASSWORD promoted to a PBKDF2 hash in the DB");
                return (user, hashed);
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to persist promoted password hash");
                return (user, hashed);
            }
        }
    }
    (user, String::new())
}

pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let mut dk = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, PBKDF2_ITERATIONS, &mut dk);
    format!(
        "pbkdf2_sha256:{}:{}:{}",
        PBKDF2_ITERATIONS,
        B64.encode(salt),
        B64.encode(dk)
    )
}

pub fn is_registration_enabled(db: &Database) -> bool {
    db.get_setting("allow_user_registration")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn verify_password(db: &Database, username: &str, password: &str) -> bool {
    let trimmed = username.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        dummy_pbkdf2(password);
        return false;
    }
    // Check multi-user table first.
    if let Some(u) = db.get_user_auth(&trimmed) {
        if u["disabled"].as_bool().unwrap_or(false) {
            dummy_pbkdf2(password);
            return false;
        }
        let stored = u["password_hash"].as_str().unwrap_or("");
        if !stored.is_empty() {
            return verify_pbkdf2_stored(stored, password);
        }
    }
    // Backward-compatible fallback for default root user (env hash / legacy setting).
    let (expected_user, stored) = get_credentials(db);
    let user_ok = constant_time_eq(
        trimmed.as_bytes(),
        expected_user.to_ascii_lowercase().as_bytes(),
    );
    if !user_ok || stored.is_empty() {
        // Constant-work dummy PBKDF2 pass to avoid leaking whether username exists via response timing.
        dummy_pbkdf2(password);
        return false;
    }
    verify_pbkdf2_stored(&stored, password)
}

pub fn set_user_password(db: &Database, username: &str, new_password: &str) -> Result<()> {
    let len = new_password.chars().count();
    if !(8..=1024).contains(&len) {
        anyhow::bail!("Password must be between 8 and 1024 characters");
    }
    let hashed = hash_password(new_password);
    let norm = username.trim().to_ascii_lowercase();
    let root_norm = get_default_username().to_ascii_lowercase();
    if db.get_user_auth(&norm).is_some() {
        db.set_user_password_hash(&norm, &hashed)?;
    } else if norm == root_norm {
        let _ = db.upsert_user(&root_norm, &root_norm, &hashed, crate::db::ROLE_ROOT);
    } else {
        anyhow::bail!("User not found");
    }
    if norm == root_norm {
        db.set_setting("password_hash", &Value::String(hashed))?;
        let pw_file = initial_password_path(db);
        if pw_file.exists() {
            if let Err(e) = std::fs::remove_file(&pw_file) {
                tracing::warn!(path = %pw_file.display(), error = %e, "failed to delete initial password file after password change");
            }
        }
    }
    Ok(())
}

pub fn set_new_password(db: &Database, new_password: &str) -> Result<()> {
    let root = get_default_username();
    set_user_password(db, &root, new_password)
}

fn sync_root_user_row(db: &Database, user: &str, stored_hash: &str) {
    let root_norm = user.trim().to_ascii_lowercase();
    if root_norm.is_empty() {
        return;
    }
    let existing = db.get_user_auth(&root_norm);
    if existing.is_none() {
        let _ = db.upsert_user(&root_norm, user.trim(), stored_hash, crate::db::ROLE_ROOT);
    } else if let Some(ref u) = existing {
        // Ensure root keeps role=root and inherits password_hash if empty.
        let need_hash =
            u["password_hash"].as_str().unwrap_or("").is_empty() && !stored_hash.is_empty();
        if need_hash {
            let _ = db.set_user_password_hash(&root_norm, stored_hash);
        }
    }
    // Migrate legacy root TOTP setting into the root user row once if unset on the user.
    if let Some(u) = db.get_user_auth(&root_norm) {
        let user_totp = u["totp_enabled"].as_bool().unwrap_or(false);
        let legacy_totp = db
            .get_setting("totp_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !user_totp && legacy_totp {
            let sec = db
                .get_setting("totp_secret")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default();
            if !sec.is_empty() {
                let _ = db.set_user_totp_enabled(&root_norm, true, &sec);
            }
        }
    }
}

pub fn ensure_initial_credentials(db: &Database) {
    let _ = get_secret(db);
    // v5.5.9 review fix (P1-2): a plaintext AGY_WEB_PASSWORD is promoted to a
    // PBKDF2 hash in the DB at startup, so it never becomes the standing
    // compare secret and no first-login dependency exists. AGY_WEB_PASSWORD_HASH
    // is already a hash and is left alone (it stays authoritative via env).
    let env_plain = std::env::var("AGY_WEB_PASSWORD")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !env_plain.is_empty() {
        let root = get_default_username();
        let root_norm = root.trim().to_ascii_lowercase();
        let (stored_hash, freshly_promoted) = match db.get_setting("password_hash") {
            Some(Value::String(s)) if !s.is_empty() => (s, false),
            _ => {
                let h = hash_password(&env_plain);
                let _ = db.set_setting("password_hash", &Value::String(h.clone()));
                tracing::info!(
                    "plaintext AGY_WEB_PASSWORD promoted to a PBKDF2 hash in the DB at startup"
                );
                (h, true)
            }
        };
        sync_root_user_row(db, &root, &stored_hash);
        if freshly_promoted {
            let _ = db.set_user_password_hash(&root_norm, &stored_hash);
        }
        return;
    }
    let (user, stored) = get_credentials(db);
    if !stored.is_empty() {
        sync_root_user_row(db, &user, &stored);
        return;
    }
    let mut rnd = [0u8; 16];
    OsRng.fill_bytes(&mut rnd);
    let initial_pw = B64U.encode(rnd);
    let hashed = hash_password(&initial_pw);
    let _ = db.set_setting("password_hash", &Value::String(hashed.clone()));
    sync_root_user_row(db, &user, &hashed);
    let pw_file = initial_password_path(db);
    let content = format!("username={}\npassword={}\n", user, initial_pw);
    if let Err(e) = write_secret_file_0600(&pw_file, &content) {
        tracing::error!(path = %pw_file.display(), error = %e, "failed to write initial password file");
    }
    println!(
        "\n============================================================\n  agy-local-web: First-run credentials generated\n  Username: {}\n  Password saved to: {} (mode 0600)\n============================================================\n",
        user,
        pw_file.display()
    );
}

pub fn initial_password_path(db: &Database) -> PathBuf {
    db.db_dir().join("initial_password.txt")
}
