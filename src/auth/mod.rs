//! Authentication, rate limiting, sessions, TOTP 2FA, and WebAuthn passkeys.

mod password;
mod session;
mod totp;
mod webauthn;

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use axum::http::HeaderMap;

use crate::util::{env_csv, lock_unpoison};

pub const SESSION_COOKIE_NAME: &str = "agy_local_session";
pub const SESSION_TTL_SECONDS: u64 = 7 * 24 * 3600;
const LOGIN_WINDOW_SECONDS: f64 = 300.0;
const LOGIN_MAX_FAILURES: usize = 5;

static RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();

pub use password::{
    ensure_initial_credentials, get_default_username, hash_password, initial_password_path,
    set_new_password, verify_password,
};
pub use session::{
    create_session_token, extract_cookie, extract_session_token, require_session,
    verify_session_token,
};
pub use totp::{
    build_totp_uri, generate_totp_secret, get_totp_secret, is_totp_enabled, render_qr_svg,
    verify_totp_code,
};
pub use webauthn::{
    begin_passkey_login, begin_passkey_registration, complete_passkey_login,
    complete_passkey_registration, get_rp_info,
};

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn canonical_ip_str(raw: &str) -> String {
    let t = raw.trim();
    if let Ok(ip) = t.parse::<std::net::IpAddr>() {
        return ip.to_canonical().to_string();
    }
    t.to_string()
}

fn is_trusted_proxy(host: &str) -> bool {
    let norm = canonical_ip_str(host);
    if matches!(norm.as_str(), "127.0.0.1" | "::1" | "localhost") {
        return true;
    }
    env_csv("AGY_TRUSTED_PROXIES")
        .iter()
        .any(|x| canonical_ip_str(x) == norm)
}

pub fn get_client_ip(headers: &HeaderMap, peer_ip: &str) -> String {
    let norm_peer = canonical_ip_str(peer_ip);
    if !norm_peer.is_empty() && is_trusted_proxy(&norm_peer) {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let hops: Vec<String> = xff
                .split(',')
                .map(canonical_ip_str)
                .filter(|s| !s.is_empty())
                .collect();
            // Walk right-to-left skipping trusted proxy hops so a client-supplied
            // leftmost X-Forwarded-For entry cannot spoof its IP for rate limiting.
            for hop in hops.iter().rev() {
                if !is_trusted_proxy(hop) {
                    return hop.clone();
                }
            }
            if let Some(first) = hops.first() {
                return first.clone();
            }
        }
    }
    if !norm_peer.is_empty() {
        norm_peer
    } else {
        "unknown".to_string()
    }
}

pub fn check_login_rate_limit(ip: &str) -> Result<(), u64> {
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    let now = Instant::now();
    if let Some(q) = map.get_mut(ip) {
        while let Some(&front) = q.front() {
            if now.duration_since(front).as_secs_f64() > LOGIN_WINDOW_SECONDS {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= LOGIN_MAX_FAILURES {
            if let Some(&oldest) = q.front() {
                let rem = (LOGIN_WINDOW_SECONDS - now.duration_since(oldest).as_secs_f64())
                    .max(1.0)
                    .ceil() as u64;
                return Err(rem);
            }
        }
        if q.is_empty() {
            map.remove(ip);
        }
    }
    Ok(())
}

pub fn record_login_failure(ip: &str) {
    const MAX_RATE_LIMIT_IPS: usize = 4096;
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    let now = Instant::now();
    if map.len() >= MAX_RATE_LIMIT_IPS && !map.contains_key(ip) {
        map.retain(|_, q| {
            q.back()
                .map(|t| now.duration_since(*t).as_secs_f64() <= LOGIN_WINDOW_SECONDS)
                .unwrap_or(false)
        });
        while map.len() >= MAX_RATE_LIMIT_IPS {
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
    map.entry(ip.to_string()).or_default().push_back(now);
}

pub fn clear_login_failures(ip: &str) {
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    lock_unpoison(lock).remove(ip);
}

pub fn reset_rate_limits_and_caches() {
    if let Some(m) = RATE_LIMIT.get() {
        lock_unpoison(m).clear();
    }
    password::clear_secret_cache();
    totp::clear_used_steps();
    webauthn::clear_challenges();
}
