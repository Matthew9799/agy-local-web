//! Authentication, rate limiting, sessions, TOTP 2FA, and WebAuthn passkeys.

mod password;
mod session;
mod totp;
mod webauthn;

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use axum::http::HeaderMap;

use crate::util::lock_unpoison;

pub const SESSION_COOKIE_NAME: &str = "agy_local_session";
const LOGIN_WINDOW_SECONDS: f64 = 300.0;
const LOGIN_MAX_FAILURES: usize = 5;
const LOGIN_GLOBAL_MAX_FAILURES: usize = 100;
const MAX_GLOBAL_RATE_LIMIT_ENTRIES: usize = 4096;

static RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();
static TOTP_PROMPT_RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    OnceLock::new();
static GLOBAL_RATE_LIMIT: OnceLock<Mutex<VecDeque<Instant>>> = OnceLock::new();

pub(crate) use password::get_secret;
pub use password::{
    ensure_initial_credentials, get_default_username, hash_password, initial_password_path,
    is_registration_enabled, set_new_password, set_user_password, verify_password,
};
pub use session::{
    create_session_token, extract_cookie, extract_session_token, require_session,
    verify_session_token,
};

/// Session-lifetime knobs live here (not in the `session` submodule) so both
/// the token verifier and the DB-layer `touch_session` idle check can use them
/// without a circular module dependency.
pub const SESSION_TTL_SECONDS: u64 = 7 * 24 * 3600;
/// Idle timeout — a session unused for this long is rejected even when the
/// absolute expiry has not been reached (review fix v5.5.9 P1-2).
pub const SESSION_IDLE_TIMEOUT_SECONDS: u64 = 24 * 3600;
/// Minimum gap between persisted `last_seen` writes for one session, so an
/// active tab does not turn every authenticated request into a SQLite UPDATE
/// on the shared connection mutex (review fix v5.5.9 P1-3 mitigation).
pub const SESSION_TOUCH_WRITE_SECS: u64 = 60;
pub use totp::{
    build_totp_uri, generate_totp_secret, get_totp_secret, get_user_totp_pending,
    get_user_totp_secret, is_totp_enabled, is_user_totp_enabled, render_qr_svg, verify_totp_code,
    verify_totp_code_for_db,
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

/// Parse a comma-separated list of IPv4/IPv6 addresses or CIDR blocks.
/// (Kept as a unit-testable pure function; the cached `TRUSTED_PROXIES` static
/// is the production path — re-parsing per request would be wasteful.)
pub(crate) fn parse_ip_list(raw: &str) -> Vec<IpNet> {
    let mut out = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if let Some((net, bits)) = item.split_once('/') {
            if let (Ok(ip), Ok(bits)) = (net.trim().parse::<IpAddr>(), bits.trim().parse::<u32>()) {
                if let Some(n) = IpNet::new(ip, bits) {
                    out.push(n);
                }
            }
            continue;
        }
        if let Ok(ip) = item.parse::<IpAddr>() {
            let bits = if ip.is_ipv4() { 32 } else { 128 };
            if let Some(n) = IpNet::new(ip, bits) {
                out.push(n);
            }
        }
    }
    out
}

/// Cached `AGY_TRUSTED_PROXIES` contents (re-parsed lazily on env change).
static TRUSTED_PROXIES: OnceLock<Mutex<(String, Vec<IpNet>)>> = OnceLock::new();

/// Minimal IPv4/IPv6 CIDR container (network + prefix bits) so the trusted
/// proxy list supports both bare addresses and CIDR ranges without adding a
/// dependency. Only `contains` is needed.
#[derive(Clone, Copy)]
pub(crate) struct IpNet {
    net: IpAddr,
    bits: u32,
}

impl IpNet {
    fn new(ip: IpAddr, bits: u32) -> Option<Self> {
        let max = if ip.is_ipv4() { 32 } else { 128 };
        if bits > max {
            return None;
        }
        let canon = ip.to_canonical();
        let eff_bits = if !ip.is_ipv4() && canon.is_ipv4() {
            if bits < 96 {
                return None;
            }
            bits - 96
        } else {
            bits
        };
        Some(Self {
            net: canon,
            bits: eff_bits,
        })
    }

    fn contains(&self, other: &IpAddr) -> bool {
        let net = self.net.to_canonical();
        let probe = other.to_canonical();
        if net.is_ipv4() != probe.is_ipv4() {
            return false;
        }
        match (net, probe) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                if self.bits == 0 {
                    return true;
                }
                let mask = if self.bits >= 32 {
                    u32::MAX
                } else {
                    !0u32 << (32 - self.bits)
                };
                (u32::from(a) & mask) == (u32::from(b) & mask)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                if self.bits == 0 {
                    return true;
                }
                let mask = if self.bits >= 128 {
                    u128::MAX
                } else {
                    !0u128 << (128 - self.bits)
                };
                (u128::from(a) & mask) == (u128::from(b) & mask)
            }
            _ => false,
        }
    }
}

fn trusted_proxy_list() -> Vec<IpNet> {
    let raw = std::env::var("AGY_TRUSTED_PROXIES").unwrap_or_default();
    let lock = TRUSTED_PROXIES.get_or_init(|| Mutex::new((String::new(), Vec::new())));
    let mut guard = lock_unpoison(lock);
    if guard.0 != raw {
        guard.0 = raw.clone();
        guard.1 = parse_ip_list(&raw);
    }
    guard.1.clone()
}

/// True when a peer address is explicitly trusted to supply `X-Forwarded-For`.
/// Review fix v5.5.9 P2-1: only addresses/CIDRs listed in `AGY_TRUSTED_PROXIES`
/// count. Loopback peers are NEVER implicitly trusted — inside Docker a
/// co-located reverse proxy or any local process could otherwise spoof the
/// rate-limiter identity via a client-supplied XFF header.
pub fn is_trusted_proxy(peer: &IpAddr) -> bool {
    trusted_proxy_list().iter().any(|n| n.contains(peer))
}

pub fn get_client_ip(headers: &HeaderMap, peer_ip: &str) -> String {
    let parsed = peer_ip.trim().parse::<IpAddr>().ok();
    let peer_is_trusted = parsed.is_some_and(|p| is_trusted_proxy(&p));
    if peer_is_trusted {
        let mut hops: Vec<IpAddr> = Vec::new();
        for hdr in headers.get_all("x-forwarded-for").iter() {
            let Ok(xff) = hdr.to_str() else {
                continue;
            };
            for part in xff.split(',') {
                let s = part.trim();
                if s.is_empty() {
                    continue;
                }
                if let Ok(hop_ip) = s.parse::<IpAddr>() {
                    hops.push(hop_ip.to_canonical());
                }
            }
        }
        // Walk right-to-left skipping trusted proxy hops so a client-supplied
        // leftmost X-Forwarded-For entry cannot spoof its IP for rate limiting.
        for hop_ip in hops.iter().rev() {
            if !is_trusted_proxy(hop_ip) {
                return hop_ip.to_canonical().to_string();
            }
        }
        if let Some(first) = hops.first() {
            return first.to_canonical().to_string();
        }
    }
    // Untrusted peer: always use the connection's peer IP, never XFF.
    match parsed {
        Some(ip) => ip.to_canonical().to_string(),
        None => peer_ip.trim().to_string(),
    }
}

pub fn rate_limit_key(ip: &str) -> String {
    let trimmed = ip.trim();
    if let Ok(parsed) = trimmed.parse::<IpAddr>() {
        match parsed.to_canonical() {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => {
                let masked = u128::from(v6) & (!0u128 << 64);
                format!("{}/64", std::net::Ipv6Addr::from(masked))
            }
        }
    } else {
        trimmed.to_string()
    }
}

pub fn check_login_rate_limit(ip: &str) -> Result<(), u64> {
    let key = rate_limit_key(ip);
    let now = Instant::now();
    {
        let global_lock = GLOBAL_RATE_LIMIT.get_or_init(|| Mutex::new(VecDeque::new()));
        let mut gq = lock_unpoison(global_lock);
        while let Some(&front) = gq.front() {
            if now.duration_since(front).as_secs_f64() > LOGIN_WINDOW_SECONDS {
                gq.pop_front();
            } else {
                break;
            }
        }
        if gq.len() >= LOGIN_GLOBAL_MAX_FAILURES {
            if let Some(&oldest) = gq.front() {
                let rem = (LOGIN_WINDOW_SECONDS - now.duration_since(oldest).as_secs_f64())
                    .max(1.0)
                    .ceil() as u64;
                return Err(rem);
            }
        }
    }
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    if let Some(q) = map.get_mut(&key) {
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
            map.remove(&key);
        }
    }
    Ok(())
}

pub fn record_login_failure(ip: &str) {
    const MAX_RATE_LIMIT_IPS: usize = 4096;
    let key = rate_limit_key(ip);
    let now = Instant::now();
    {
        let global_lock = GLOBAL_RATE_LIMIT.get_or_init(|| Mutex::new(VecDeque::new()));
        let mut gq = lock_unpoison(global_lock);
        while let Some(&front) = gq.front() {
            if now.duration_since(front).as_secs_f64() > LOGIN_WINDOW_SECONDS {
                gq.pop_front();
            } else {
                break;
            }
        }
        while gq.len() >= MAX_GLOBAL_RATE_LIMIT_ENTRIES {
            gq.pop_front();
        }
        gq.push_back(now);
    }
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    if map.len() >= MAX_RATE_LIMIT_IPS && !map.contains_key(&key) {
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
    map.entry(key).or_default().push_back(now);
}

pub fn clear_login_failures(ip: &str) {
    let key = rate_limit_key(ip);
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    lock_unpoison(lock).remove(&key);
}

fn totp_prompt_key(ip: &str, username: &str) -> String {
    format!(
        "{}|{}",
        rate_limit_key(ip),
        username.trim().to_ascii_lowercase()
    )
}

/// Separate per-(IP/64, username) rate limiter for empty-TOTP step-1 prompts so
/// legitimate 2-step logins never poison `GLOBAL_RATE_LIMIT` server-wide.
pub fn check_totp_prompt_rate_limit(ip: &str, username: &str) -> Result<(), u64> {
    let key = totp_prompt_key(ip, username);
    let now = Instant::now();
    let lock = TOTP_PROMPT_RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    if let Some(q) = map.get_mut(&key) {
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
            map.remove(&key);
        }
    }
    Ok(())
}

pub fn record_totp_prompt_attempt(ip: &str, username: &str) {
    const MAX_ENTRIES: usize = 4096;
    let key = totp_prompt_key(ip, username);
    let now = Instant::now();
    let lock = TOTP_PROMPT_RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    if map.len() >= MAX_ENTRIES && !map.contains_key(&key) {
        map.retain(|_, q| {
            q.back()
                .map(|t| now.duration_since(*t).as_secs_f64() <= LOGIN_WINDOW_SECONDS)
                .unwrap_or(false)
        });
    }
    map.entry(key).or_default().push_back(now);
}

pub fn clear_totp_prompt_attempts(ip: &str, username: &str) {
    let key = totp_prompt_key(ip, username);
    let lock = TOTP_PROMPT_RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    lock_unpoison(lock).remove(&key);
}

pub fn reset_rate_limits_and_caches() {
    if let Some(m) = RATE_LIMIT.get() {
        lock_unpoison(m).clear();
    }
    if let Some(m) = TOTP_PROMPT_RATE_LIMIT.get() {
        lock_unpoison(m).clear();
    }
    if let Some(g) = GLOBAL_RATE_LIMIT.get() {
        lock_unpoison(g).clear();
    }
    password::clear_secret_cache();
    totp::clear_used_steps();
    webauthn::clear_challenges();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rust 2024 / recent nightly removed `std::env::set_var`/`remove_var`
    /// (process-global mutation is unsound with concurrent tests), and the
    /// `AGY_TRUSTED_PROXIES`-driven tests below mutate the same process env:
    /// they MUST run serialized with each other. A process-wide test mutex is
    /// the standard guard (the lib under test reads env at call time via
    /// `trusted_proxy_list()`'s cache).
    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn ip_net_contains_matches_bare_and_cidr_entries() {
        let list = parse_ip_list("10.0.0.5, 192.168.1.0/24, fe80::/10, junk, 1.2.3.4/33");
        assert_eq!(list.len(), 3, "invalid entries must be dropped");
        assert!(list[0].contains(&"10.0.0.5".parse().unwrap()));
        assert!(!list[0].contains(&"10.0.0.6".parse().unwrap()));
        for ip in ["192.168.1.0", "192.168.1.42", "192.168.1.255"] {
            assert!(
                list[1].contains(&ip.parse().unwrap()),
                "{ip} should match /24"
            );
        }
        assert!(!list[1].contains(&"192.168.2.1".parse().unwrap()));
        assert!(list[2].contains(&"fe80::1".parse().unwrap()));
        assert!(list[2].contains(&"febf::ffff".parse().unwrap()));
        assert!(!list[2].contains(&"fec0::1".parse().unwrap()));
        // Family mismatch never matches.
        assert!(!list[0].contains(&"::1".parse().unwrap()));
    }

    #[test]
    fn untrusted_peer_ignores_xff_entirely() {
        // Review fix v5.5.9 P2-1: a loopback (or any unlisted) peer must never
        // get its rate-limiter identity from a client-supplied X-Forwarded-For.
        let _guard = lock_unpoison(&ENV_TEST_LOCK);
        std::env::remove_var("AGY_TRUSTED_PROXIES");
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-forwarded-for", "203.0.113.9".parse().unwrap());
        assert_eq!(get_client_ip(&hdrs, "127.0.0.1"), "127.0.0.1");
        assert_eq!(get_client_ip(&hdrs, "172.17.0.5"), "172.17.0.5");
    }

    #[test]
    fn explicit_trusted_proxy_uses_rightmost_untrusted_hop() {
        let _guard = lock_unpoison(&ENV_TEST_LOCK);
        std::env::set_var("AGY_TRUSTED_PROXIES", "127.0.0.1,10.0.0.0/24");
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-forwarded-for", "203.0.113.9, 10.0.0.1".parse().unwrap());
        assert_eq!(get_client_ip(&hdrs, "127.0.0.1"), "203.0.113.9");
        std::env::remove_var("AGY_TRUSTED_PROXIES");
    }
}
