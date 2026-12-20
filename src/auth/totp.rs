use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use super::constant_time_eq;
use crate::db::Database;
use crate::util::{lock_unpoison, now_ts};

const MAX_USED_TOTP_ENTRIES: usize = 4096;

static USED_TOTP: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();

static LAST_TOTP_STEP: OnceLock<Mutex<HashMap<String, (i64, f64)>>> = OnceLock::new();

pub(super) fn clear_used_steps() {
    if let Some(m) = USED_TOTP.get() {
        lock_unpoison(m).clear();
    }
    if let Some(m) = LAST_TOTP_STEP.get() {
        lock_unpoison(m).clear();
    }
}

pub fn generate_totp_secret() -> String {
    let mut b = [0u8; 20];
    OsRng.fill_bytes(&mut b);
    data_encoding::BASE32_NOPAD.encode(&b)
}

fn normalize_b32(secret_b32: &str) -> String {
    secret_b32
        .trim()
        .to_uppercase()
        .trim_end_matches('=')
        .to_string()
}

fn totp_at(secret_b32: &str, counter: u64) -> Option<String> {
    let clean = normalize_b32(secret_b32);
    let key = data_encoding::BASE32_NOPAD.decode(clean.as_bytes()).ok()?;
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(&key).ok()?;
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[19] & 0x0f) as usize;
    let bin = ((digest[offset] as u32 & 0x7f) << 24)
        | ((digest[offset + 1] as u32) << 16)
        | ((digest[offset + 2] as u32) << 8)
        | (digest[offset + 3] as u32);
    Some(format!("{:06}", bin % 1_000_000))
}

const TOTP_LAST_STEP_SETTING: &str = "totp_last_step";

fn verify_totp_code_inner(
    db: Option<&Database>,
    secret_b32: &str,
    code: &str,
    window: i64,
    consume: bool,
) -> bool {
    let clean: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean.len() != 6 {
        return false;
    }
    let norm_secret = normalize_b32(secret_b32);
    let now = now_ts();
    let step = (now / 30.0).floor() as i64;
    let mut hasher = Sha256::new();
    hasher.update(norm_secret.as_bytes());
    let tag = hex::encode(hasher.finalize());
    let tag_short = &tag[..16];

    for delta in -window..=window {
        let cand_step = step + delta;
        if cand_step < 0 {
            continue;
        }
        if let Some(expected) = totp_at(&norm_secret, cand_step as u64) {
            if constant_time_eq(expected.as_bytes(), clean.as_bytes()) {
                if consume {
                    let key = format!("{}:{}", tag_short, cand_step);
                    // Read persisted monotonic last_step outside in-memory mutexes.
                    let persisted_step = db.and_then(|database| {
                        database
                            .get_setting(TOTP_LAST_STEP_SETTING)
                            .and_then(|v| v.get(tag_short).and_then(|x| x.as_i64()))
                    });
                    if let Some(p_step) = persisted_step {
                        if cand_step <= p_step {
                            return false;
                        }
                    }

                    // Check & reserve in memory under short-lived mutexes only.
                    {
                        let last_lock = LAST_TOTP_STEP.get_or_init(|| Mutex::new(HashMap::new()));
                        let mut last_map = lock_unpoison(last_lock);
                        last_map.retain(|_, (_, ts)| *ts >= now - 300.0);
                        if let Some(&(last_step, _)) = last_map.get(tag_short) {
                            if cand_step <= last_step {
                                return false;
                            }
                        }
                        if last_map.len() >= MAX_USED_TOTP_ENTRIES {
                            if let Some(oldest_k) = last_map
                                .iter()
                                .min_by(|a, b| {
                                    a.1 .1
                                        .partial_cmp(&b.1 .1)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                })
                                .map(|(k, _)| k.clone())
                            {
                                last_map.remove(&oldest_k);
                            }
                        }
                        last_map.insert(tag_short.to_string(), (cand_step, now));
                    }
                    {
                        let lock = USED_TOTP.get_or_init(|| Mutex::new(HashMap::new()));
                        let mut map = lock_unpoison(lock);
                        map.retain(|_, ts| *ts >= now - 120.0);
                        if map.contains_key(&key) {
                            return false;
                        }
                        while map.len() >= MAX_USED_TOTP_ENTRIES {
                            if let Some(oldest_k) = map
                                .iter()
                                .min_by(|a, b| {
                                    a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal)
                                })
                                .map(|(k, _)| k.clone())
                            {
                                map.remove(&oldest_k);
                            } else {
                                break;
                            }
                        }
                        map.insert(key, now);
                    }

                    // Persist monotonic last_step outside in-memory mutexes.
                    if let Some(database) = db {
                        let mut obj = database
                            .get_setting(TOTP_LAST_STEP_SETTING)
                            .and_then(|v| v.as_object().cloned())
                            .unwrap_or_default();
                        let cur = obj.get(tag_short).and_then(|v| v.as_i64()).unwrap_or(-1);
                        if cand_step > cur {
                            obj.insert(tag_short.to_string(), serde_json::json!(cand_step));
                            if let Err(e) = database.set_setting(
                                TOTP_LAST_STEP_SETTING,
                                &serde_json::Value::Object(obj),
                            ) {
                                tracing::error!(error = %e, "failed to persist totp_last_step");
                                return false;
                            }
                        } else {
                            return false;
                        }
                    }
                }
                return true;
            }
        }
    }
    false
}

pub fn verify_totp_code(secret_b32: &str, code: &str, window: i64, consume: bool) -> bool {
    verify_totp_code_inner(None, secret_b32, code, window, consume)
}

pub fn verify_totp_code_for_db(
    db: &Database,
    secret_b32: &str,
    code: &str,
    window: i64,
    consume: bool,
) -> bool {
    verify_totp_code_inner(Some(db), secret_b32, code, window, consume)
}

pub fn is_totp_enabled(db: &Database) -> bool {
    db.get_setting("totp_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn get_totp_secret(db: &Database) -> String {
    db.get_setting("totp_secret")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

pub fn is_user_totp_enabled(db: &Database, username: &str) -> bool {
    let norm = username.trim().to_ascii_lowercase();
    if let Some(u) = db.get_user_auth(&norm) {
        if u["totp_enabled"].as_bool().unwrap_or(false) {
            return true;
        }
    }
    if norm == super::get_default_username().to_ascii_lowercase() {
        return is_totp_enabled(db);
    }
    false
}

pub fn get_user_totp_secret(db: &Database, username: &str) -> String {
    let norm = username.trim().to_ascii_lowercase();
    if let Some(u) = db.get_user_auth(&norm) {
        let sec = u["totp_secret"].as_str().unwrap_or("");
        if !sec.is_empty() {
            return sec.to_string();
        }
    }
    if norm == super::get_default_username().to_ascii_lowercase() {
        return get_totp_secret(db);
    }
    String::new()
}

pub fn get_user_totp_pending(db: &Database, username: &str) -> String {
    let norm = username.trim().to_ascii_lowercase();
    if let Some(u) = db.get_user_auth(&norm) {
        let sec = u["totp_pending_secret"].as_str().unwrap_or("");
        if !sec.is_empty() {
            return sec.to_string();
        }
    }
    if norm == super::get_default_username().to_ascii_lowercase() {
        return db
            .get_setting("totp_pending_secret")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
    }
    String::new()
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn build_totp_uri(username: &str, secret_b32: &str) -> String {
    let issuer = "Antigravity Local";
    let label = url_encode_component(&format!("{}:{}", issuer, username));
    let iss = url_encode_component(issuer);
    format!(
        "otpauth://totp/{}?secret={}&issuer={}&algorithm=SHA1&digits=6&period=30",
        label, secret_b32, iss
    )
}

pub fn render_qr_svg(data: &str) -> String {
    match qrcode::QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::M) {
        Ok(code) => code
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(200, 200)
            .quiet_zone(true)
            .dark_color(qrcode::render::svg::Color("#e6edf7"))
            .light_color(qrcode::render::svg::Color("#111622"))
            .build(),
        Err(_) => String::new(),
    }
}
