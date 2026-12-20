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

static CACHED_SECRET: OnceLock<Mutex<Option<Vec<u8>>>> = OnceLock::new();

pub(super) fn clear_secret_cache() {
    if let Some(c) = CACHED_SECRET.get() {
        *lock_unpoison(c) = None;
    }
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
            return false;
        }
        let Ok(iters) = parts[1].parse::<u32>() else {
            return false;
        };
        if !(10_000..=5_000_000).contains(&iters) {
            return false;
        }
        let Ok(salt) = B64.decode(parts[2].as_bytes()) else {
            return false;
        };
        let Ok(expected_dk) = B64.decode(parts[3].as_bytes()) else {
            return false;
        };
        if salt.len() < 16 || expected_dk.len() != 32 {
            return false;
        }
        let mut actual_dk = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iters, &mut actual_dk);
        return constant_time_eq(&actual_dk, &expected_dk);
    }
    constant_time_eq(password.as_bytes(), stored.as_bytes())
}

fn write_secret_file_0600(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::error!(path = %path.display(), error = %e, "failed to create parent directory for secret file");
            return;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
        {
            Ok(mut f) => {
                if let Err(e) = f.set_permissions(std::fs::Permissions::from_mode(0o600)) {
                    tracing::error!(path = %path.display(), error = %e, "failed to enforce 0600 permissions on secret file");
                }
                if let Err(e) = f.write_all(content.as_bytes()) {
                    tracing::error!(path = %path.display(), error = %e, "failed to write secret file");
                }
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "failed to open secret file with 0600 permissions");
            }
        }
    }
    #[cfg(not(unix))]
    if let Err(e) = std::fs::write(path, content) {
        tracing::error!(path = %path.display(), error = %e, "failed to write secret file");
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
            write_secret_file_0600(&sec_path, &hex_sec);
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
    let env_hash = std::env::var("AGY_WEB_PASSWORD_HASH").unwrap_or_default();
    if !env_hash.is_empty() {
        return (user, env_hash);
    }
    let env_plain = std::env::var("AGY_WEB_PASSWORD").unwrap_or_default();
    (user, env_plain)
}

pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let mut dk = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, 200_000, &mut dk);
    format!(
        "pbkdf2_sha256:200000:{}:{}",
        B64.encode(salt),
        B64.encode(dk)
    )
}

pub fn verify_password(db: &Database, username: &str, password: &str) -> bool {
    let (expected_user, stored) = get_credentials(db);
    let user_ok = constant_time_eq(username.trim().as_bytes(), expected_user.as_bytes());
    if !user_ok || stored.is_empty() {
        // Constant-work dummy PBKDF2 pass to avoid leaking whether username exists via response timing.
        let mut dummy_dk = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(
            password.as_bytes(),
            b"agy-dummy-salt-01",
            200_000,
            &mut dummy_dk,
        );
        return false;
    }
    // Review fix (P1-2): a plaintext AGY_WEB_PASSWORD used to stay in the
    // process environment as a standing compare secret. Promote it to a
    // PBKDF2 hash in the DB on a successful match — the DB hash wins on all
    // later logins (get_credentials prefers it).
    let matched = verify_pbkdf2_stored(&stored, password);
    if matched {
        promote_plaintext_env_credential(db, &stored, password);
    }
    matched
}

fn promote_plaintext_env_credential(db: &Database, stored: &str, password: &str) {
    let env_plain = std::env::var("AGY_WEB_PASSWORD")
        .unwrap_or_default()
        .trim()
        .to_string();
    if env_plain.is_empty() || stored != env_plain {
        return;
    }
    let hashed = hash_password(password);
    match db.set_setting("password_hash", &Value::String(hashed)) {
        Ok(()) => tracing::info!("plaintext AGY_WEB_PASSWORD promoted to a PBKDF2 hash in the DB"),
        Err(e) => tracing::warn!(error = %e, "failed to persist promoted password hash"),
    }
}

pub fn set_new_password(db: &Database, new_password: &str) -> Result<()> {
    if new_password.len() < 8 {
        anyhow::bail!("Password must be at least 8 characters");
    }
    db.set_setting("password_hash", &Value::String(hash_password(new_password)))?;
    Ok(())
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
        if !matches!(db.get_setting("password_hash"), Some(Value::String(s)) if !s.is_empty()) {
            let _ = db.set_setting("password_hash", &Value::String(hash_password(&env_plain)));
            tracing::info!(
                "plaintext AGY_WEB_PASSWORD promoted to a PBKDF2 hash in the DB at startup"
            );
        }
        return;
    }
    let (user, stored) = get_credentials(db);
    if !stored.is_empty() {
        return;
    }
    let mut rnd = [0u8; 16];
    OsRng.fill_bytes(&mut rnd);
    let initial_pw = B64U.encode(rnd);
    let _ = db.set_setting("password_hash", &Value::String(hash_password(&initial_pw)));
    let pw_file = initial_password_path(db);
    let content = format!("username={}\npassword={}\n", user, initial_pw);
    write_secret_file_0600(&pw_file, &content);
    println!(
        "\n============================================================\n  agy-local-web: First-run credentials generated\n  Username: {}\n  Password saved to: {} (mode 0600)\n============================================================\n",
        user,
        pw_file.display()
    );
}

pub fn initial_password_path(db: &Database) -> PathBuf {
    db.db_dir().join("initial_password.txt")
}
