use anyhow::Result;
use axum::http::HeaderMap;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE, URL_SAFE_NO_PAD as B64U};
use base64::Engine;
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use sha2::Sha256;

use super::password::get_secret;
use super::{constant_time_eq, SESSION_COOKIE_NAME, SESSION_TTL_SECONDS};
use crate::db::Database;
use crate::util::now_ts;

pub fn create_session_token(
    db: &Database,
    username: &str,
    ip: &str,
    user_agent: &str,
) -> Result<(String, String)> {
    let mut id_bytes = [0u8; 16];
    OsRng.fill_bytes(&mut id_bytes);
    let sid = hex::encode(id_bytes);
    let now = now_ts() as u64;
    let exp = now + SESSION_TTL_SECONDS;
    db.create_session(&sid, username, ip, user_agent, exp as f64)?;
    let payload = json!({"sid": sid, "u": username, "iat": now, "exp": exp});
    let payload_str = serde_json::to_string(&payload)?;
    let raw = B64
        .encode(payload_str.as_bytes())
        .replace('+', "-")
        .replace('/', "_");
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&get_secret(db))?;
    mac.update(raw.as_bytes());
    let sig = hex::encode(mac.finalize().into_bytes());
    Ok((format!("{}.{}", raw, sig), sid))
}

pub fn verify_session_token(db: &Database, token: Option<&str>) -> Option<Value> {
    let tok = token?.trim();
    let (raw, sig) = tok.rsplit_once('.')?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&get_secret(db)).ok()?;
    mac.update(raw.as_bytes());
    let expected_sig = hex::encode(mac.finalize().into_bytes());
    if !constant_time_eq(sig.as_bytes(), expected_sig.as_bytes()) {
        return None;
    }
    let decoded = URL_SAFE
        .decode(raw.as_bytes())
        .or_else(|_| B64U.decode(raw.trim_end_matches('=').as_bytes()))
        .ok()?;
    let payload: Value = serde_json::from_slice(&decoded).ok()?;
    let exp = payload["exp"].as_u64().unwrap_or(0);
    if exp < now_ts() as u64 {
        return None;
    }
    let sid = payload["sid"].as_str().filter(|s| !s.is_empty())?;
    let db_sess = db.touch_session(sid)?;
    // v5.5.0 hardening: the username claim is mandatory — a token without it
    // used to skip the DB binding check entirely.
    let tok_user = payload["u"].as_str()?;
    if db_sess["username"].as_str() != Some(tok_user) {
        return None;
    }
    if db.is_user_disabled(tok_user) {
        return None;
    }
    Some(payload)
}

pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(axum::http::header::COOKIE).iter() {
        if let Ok(s) = val.to_str() {
            for part in s.split(';') {
                if let Some((k, v)) = part.trim().split_once('=') {
                    if k.trim() == name {
                        return Some(v.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn extract_session_token(headers: &HeaderMap) -> Option<String> {
    extract_cookie(headers, SESSION_COOKIE_NAME).or_else(|| {
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .map(|s| s.trim().to_string())
    })
}

#[allow(clippy::result_unit_err)]
pub fn require_session(db: &Database, headers: &HeaderMap) -> Result<Value, ()> {
    let tok = extract_session_token(headers);
    verify_session_token(db, tok.as_deref()).ok_or(())
}
