//! Shared auth helpers: rate limits, session cookies, root check. Split 1:1 from `auth.rs` (v5.22.0).

use axum::http::{HeaderMap, HeaderValue};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::auth::{get_rp_info, SESSION_COOKIE_NAME, SESSION_TTL_SECONDS};

use crate::util::{env_truthy, lock_unpoison};

static PASSKEY_BEGIN_RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    OnceLock::new();
static REGISTER_RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();

pub(super) fn check_register_rate_limit(ip: &str) -> Result<(), u64> {
    const WINDOW_SECS: f64 = 3600.0;
    const MAX_REQUESTS: usize = 10;
    const MAX_IPS: usize = 4096;
    let lock = REGISTER_RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    let now = Instant::now();
    if map.len() >= MAX_IPS && !map.contains_key(ip) {
        map.retain(|_, q| {
            q.back()
                .map(|t| now.duration_since(*t).as_secs_f64() <= WINDOW_SECS)
                .unwrap_or(false)
        });
        while map.len() >= MAX_IPS {
            if let Some(oldest_k) = map
                .iter()
                .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_k);
            } else {
                break;
            }
        }
    }
    let q = map.entry(ip.to_string()).or_default();
    while let Some(&front) = q.front() {
        if now.duration_since(front).as_secs_f64() > WINDOW_SECS {
            q.pop_front();
        } else {
            break;
        }
    }
    if q.len() >= MAX_REQUESTS {
        let rem = q
            .front()
            .map(|&oldest| {
                (WINDOW_SECS - now.duration_since(oldest).as_secs_f64())
                    .max(1.0)
                    .ceil() as u64
            })
            .unwrap_or(60);
        return Err(rem);
    }
    q.push_back(now);
    Ok(())
}

pub(super) fn check_passkey_begin_rate_limit(ip: &str) -> Result<(), u64> {
    const WINDOW_SECS: f64 = 60.0;
    const MAX_REQUESTS: usize = 20;
    const MAX_IPS: usize = 4096;
    let lock = PASSKEY_BEGIN_RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    let now = Instant::now();
    if map.len() >= MAX_IPS && !map.contains_key(ip) {
        map.retain(|_, q| {
            q.back()
                .map(|t| now.duration_since(*t).as_secs_f64() <= WINDOW_SECS)
                .unwrap_or(false)
        });
        while map.len() >= MAX_IPS {
            if let Some(oldest_k) = map
                .iter()
                .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_k);
            } else {
                break;
            }
        }
    }
    let q = map.entry(ip.to_string()).or_default();
    while let Some(&front) = q.front() {
        if now.duration_since(front).as_secs_f64() > WINDOW_SECS {
            q.pop_front();
        } else {
            break;
        }
    }
    if q.len() >= MAX_REQUESTS {
        let rem = q
            .front()
            .map(|&oldest| {
                (WINDOW_SECS - now.duration_since(oldest).as_secs_f64())
                    .max(1.0)
                    .ceil() as u64
            })
            .unwrap_or(1);
        return Err(rem);
    }
    q.push_back(now);
    Ok(())
}

pub(super) fn cookie_secure_suffix(headers: &HeaderMap) -> &'static str {
    let origin_https = get_rp_info(headers)
        .1
        .to_ascii_lowercase()
        .starts_with("https://");
    if env_truthy("AGY_FORCE_SECURE_COOKIE") || origin_https {
        "; Secure"
    } else {
        ""
    }
}

pub(super) fn set_session_cookie_header(token: &str, headers: &HeaderMap) -> HeaderValue {
    let secure = cookie_secure_suffix(headers);
    let val = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECONDS}{secure}"
    );
    HeaderValue::from_str(&val).unwrap_or_else(|_| HeaderValue::from_static(""))
}

pub(super) fn clear_session_cookie_header(headers: &HeaderMap) -> HeaderValue {
    let secure = cookie_secure_suffix(headers);
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}"
    ))
    .unwrap_or_else(|_| HeaderValue::from_static(""))
}

pub(super) fn user_is_root(db: &crate::db::Database, username: &str) -> bool {
    db.is_user_root(username)
}
