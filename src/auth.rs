use crate::db::Database;
use anyhow::Result;
use axum::http::HeaderMap;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64U};
use base64::Engine;
use ciborium::value::Value as CborVal;
use ed25519_dalek::{Signature as EdSig, Verifier as EdVerifier, VerifyingKey as EdVk};
use hmac::{Hmac, Mac};
use p256::ecdsa::{Signature as P256Sig, VerifyingKey as P256Vk};
use p256::elliptic_curve::sec1::FromEncodedPoint;
use p256::EncodedPoint;
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const SESSION_COOKIE_NAME: &str = "agy_local_session";
pub const SESSION_TTL_SECONDS: u64 = 7 * 24 * 3600;
const LOGIN_WINDOW_SECONDS: f64 = 300.0;
const LOGIN_MAX_FAILURES: usize = 5;
const CHALLENGE_TTL_SECONDS: f64 = 300.0;

static RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();
static CACHED_SECRET: OnceLock<Mutex<Option<Vec<u8>>>> = OnceLock::new();
static USED_TOTP: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();
type WebauthnChal = (Vec<u8>, f64);
static WEBAUTHN_CHALS: OnceLock<Mutex<HashMap<String, WebauthnChal>>> = OnceLock::new();

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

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

fn is_trusted_proxy(host: &str) -> bool {
    if matches!(host, "127.0.0.1" | "::1" | "localhost") {
        return true;
    }
    if let Ok(extra) = std::env::var("AGY_TRUSTED_PROXIES") {
        return extra.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).any(|x| x == host);
    }
    false
}

pub fn get_client_ip(headers: &HeaderMap, peer_ip: &str) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if peer_ip.is_empty() || is_trusted_proxy(peer_ip) {
            if let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
                return first.to_string();
            }
        }
    }
    if !peer_ip.is_empty() {
        peer_ip.to_string()
    } else {
        "unknown".to_string()
    }
}

pub fn check_login_rate_limit(ip: &str) -> Result<(), u64> {
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock.lock().unwrap();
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
            let oldest = *q.front().unwrap();
            let rem = (LOGIN_WINDOW_SECONDS - now.duration_since(oldest).as_secs_f64()).max(1.0).ceil() as u64;
            return Err(rem);
        }
        if q.is_empty() {
            map.remove(ip);
        }
    }
    Ok(())
}

pub fn record_login_failure(ip: &str) {
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock.lock().unwrap();
    let now = Instant::now();
    map.entry(ip.to_string()).or_default().push_back(now);
    if map.len() > 512 {
        map.retain(|_, q| q.back().map(|t| now.duration_since(*t).as_secs_f64() <= LOGIN_WINDOW_SECONDS).unwrap_or(false));
    }
}

pub fn clear_login_failures(ip: &str) {
    let lock = RATE_LIMIT.get_or_init(|| Mutex::new(HashMap::new()));
    lock.lock().unwrap().remove(ip);
}

pub fn reset_rate_limits_and_caches() {
    if let Some(m) = RATE_LIMIT.get() {
        m.lock().unwrap().clear();
    }
    if let Some(c) = CACHED_SECRET.get() {
        *c.lock().unwrap() = None;
    }
}

fn get_secret(db: &Database) -> Vec<u8> {
    let lock = CACHED_SECRET.get_or_init(|| Mutex::new(None));
    {
        if let Some(ref sec) = *lock.lock().unwrap() {
            return sec.clone();
        }
    }
    let env_sec = std::env::var("AGY_WEB_SECRET").unwrap_or_default().trim().to_string();
    let bytes = if !env_sec.is_empty() {
        env_sec.into_bytes()
    } else {
        let sec_path = db.db_dir().join(".agy_web_secret");
        let existing = std::fs::read_to_string(&sec_path).ok().map(|s| s.trim().to_string()).unwrap_or_default();
        if !existing.is_empty() {
            existing.into_bytes()
        } else {
            let mut raw = [0u8; 32];
            OsRng.fill_bytes(&mut raw);
            let hex_sec = hex::encode(raw);
            let _ = std::fs::create_dir_all(db.db_dir());
            let _ = std::fs::write(&sec_path, &hex_sec);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&sec_path, std::fs::Permissions::from_mode(0o600));
            }
            hex_sec.into_bytes()
        }
    };
    *lock.lock().unwrap() = Some(bytes.clone());
    bytes
}

pub fn get_default_username() -> String {
    let u = std::env::var("AGY_WEB_USERNAME").unwrap_or_else(|_| "admin".to_string());
    let t = u.trim();
    if t.is_empty() { "admin".to_string() } else { t.to_string() }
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
    format!("pbkdf2_sha256:200000:{}:{}", B64.encode(salt), B64.encode(dk))
}

pub fn verify_password(db: &Database, username: &str, password: &str) -> bool {
    let (expected_user, stored) = get_credentials(db);
    if !constant_time_eq(username.trim().as_bytes(), expected_user.as_bytes()) {
        return false;
    }
    if stored.is_empty() {
        return false;
    }
    if stored.starts_with("pbkdf2_sha256:") || stored.starts_with("pbkdf2_sha256$") {
        let sep = if stored.starts_with("pbkdf2_sha256:") { ':' } else { '$' };
        let parts: Vec<&str> = stored.splitn(4, sep).collect();
        if parts.len() != 4 {
            return false;
        }
        let Ok(iters) = parts[1].parse::<u32>() else {
            return false;
        };
        let Ok(salt) = B64.decode(parts[2].as_bytes()) else {
            return false;
        };
        let Ok(expected_dk) = B64.decode(parts[3].as_bytes()) else {
            return false;
        };
        let mut actual_dk = vec![0u8; expected_dk.len()];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iters, &mut actual_dk);
        return constant_time_eq(&actual_dk, &expected_dk);
    }
    constant_time_eq(password.as_bytes(), stored.as_bytes())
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
    let (user, stored) = get_credentials(db);
    if !stored.is_empty() {
        return;
    }
    let mut rnd = [0u8; 16];
    OsRng.fill_bytes(&mut rnd);
    let initial_pw = B64U.encode(rnd);
    let _ = db.set_setting("password_hash", &Value::String(hash_password(&initial_pw)));
    let pw_file = db.db_dir().join("initial_password.txt");
    let content = format!("username={}\npassword={}\n", user, initial_pw);
    if let Some(parent) = pw_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&pw_file, content);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&pw_file, std::fs::Permissions::from_mode(0o600));
    }
    println!(
        "\n============================================================\n  agy-local-web: First-run credentials generated\n  Username: {}\n  Password saved to: {} (mode 0600)\n============================================================\n",
        user,
        pw_file.display()
    );
}

// ---------- Signed Sessions ----------
pub fn create_session_token(db: &Database, username: &str, ip: &str, user_agent: &str) -> Result<(String, String)> {
    let mut id_bytes = [0u8; 16];
    OsRng.fill_bytes(&mut id_bytes);
    let sid = hex::encode(id_bytes);
    let now = now_secs() as u64;
    let exp = now + SESSION_TTL_SECONDS;
    db.create_session(&sid, username, ip, user_agent, exp as f64)?;
    let payload = json!({"sid": sid, "u": username, "iat": now, "exp": exp});
    let payload_str = serde_json::to_string(&payload)?;
    let raw = B64.encode(payload_str.as_bytes()).replace('+', "-").replace('/', "_");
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
    let decoded = base64::engine::general_purpose::URL_SAFE
        .decode(raw.as_bytes())
        .or_else(|_| B64U.decode(raw.trim_end_matches('=').as_bytes()))
        .ok()?;
    let payload: Value = serde_json::from_slice(&decoded).ok()?;
    let exp = payload["exp"].as_u64().unwrap_or(0);
    if exp < now_secs() as u64 {
        return None;
    }
    if let Some(sid) = payload["sid"].as_str().filter(|s| !s.is_empty()) {
        db.touch_session(sid)?;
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

#[allow(clippy::result_unit_err)]
pub fn require_session(db: &Database, headers: &HeaderMap) -> Result<Value, ()> {
    let tok = extract_cookie(headers, SESSION_COOKIE_NAME).or_else(|| {
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .map(|s| s.trim().to_string())
    });
    verify_session_token(db, tok.as_deref()).ok_or(())
}

// ---------- RFC 6238 TOTP ----------
pub fn generate_totp_secret() -> String {
    let mut b = [0u8; 20];
    OsRng.fill_bytes(&mut b);
    data_encoding::BASE32_NOPAD.encode(&b)
}

fn totp_at(secret_b32: &str, counter: u64) -> Option<String> {
    let clean = secret_b32.trim().to_uppercase();
    let key = data_encoding::BASE32_NOPAD
        .decode(clean.trim_end_matches('=').as_bytes())
        .ok()?;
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

pub fn verify_totp_code(secret_b32: &str, code: &str, window: i64, consume: bool) -> bool {
    let clean: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean.len() != 6 {
        return false;
    }
    let now = now_secs();
    let step = (now / 30.0).floor() as i64;
    let mut hasher = Sha256::new();
    hasher.update(secret_b32.as_bytes());
    let tag = hex::encode(hasher.finalize());
    let tag_short = &tag[..16];

    for delta in -window..=window {
        let cand_step = step + delta;
        if cand_step < 0 {
            continue;
        }
        if let Some(expected) = totp_at(secret_b32, cand_step as u64) {
            if constant_time_eq(expected.as_bytes(), clean.as_bytes()) {
                if consume {
                    let key = format!("{}:{}", tag_short, cand_step);
                    let lock = USED_TOTP.get_or_init(|| Mutex::new(HashMap::new()));
                    let mut map = lock.lock().unwrap();
                    map.retain(|_, ts| *ts >= now - 120.0);
                    if map.contains_key(&key) {
                        return false;
                    }
                    map.insert(key, now);
                }
                return true;
            }
        }
    }
    false
}

pub fn is_totp_enabled(db: &Database) -> bool {
    db.get_setting("totp_enabled").and_then(|v| v.as_bool()).unwrap_or(false)
        && !get_totp_secret(db).is_empty()
}

pub fn get_totp_secret(db: &Database) -> String {
    db.get_setting("totp_secret")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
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

// ---------- WebAuthn / Passkeys ----------
/// v5.3.7 security hardening: rp_id and the expected origin are now derived
/// from the *server-side* `Host` header only. They previously preferred the
/// client-controlled `X-Forwarded-Host`/`X-Forwarded-Proto`, letting a request
/// that carries spoofed forwarding headers steer challenge binding (the origin
/// check passed if EITHER the full origin matched OR only the host matched).
/// Exact origin equality (scheme + host + port) is enforced by callers via
/// the same derivation. Set AGY_WEB_ORIGIN (e.g. "https://agy.example.com")
/// when behind a reverse proxy to pin the canonical origin instead.
pub fn get_rp_info(headers: &HeaderMap) -> (String, String) {
    if let Ok(pinned) = std::env::var("AGY_WEB_ORIGIN") {
        let t = pinned.trim().trim_end_matches('/');
        if !t.is_empty() {
            let rp_id = t
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .split(':')
                .next()
                .unwrap_or("localhost")
                .to_lowercase();
            return (rp_id, t.to_string());
        }
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .trim()
        .to_string();
    let rp_id = host.split(':').next().unwrap_or("localhost").trim().to_lowercase();
    let proto = if is_loopback_request(headers) { "http" } else { "https" };
    let origin = format!("{}://{}", proto, host);
    (rp_id, origin)
}

fn is_loopback_request(headers: &HeaderMap) -> bool {
    matches!(
        headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost")
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or("localhost"),
        "localhost" | "127.0.0.1" | "::1"
    )
}

fn store_challenge(key: &str, chal: Vec<u8>) {
    let now = now_secs();
    let lock = WEBAUTHN_CHALS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock.lock().unwrap();
    map.retain(|_, (_, ts)| now - *ts <= CHALLENGE_TTL_SECONDS);
    map.insert(key.to_string(), (chal, now));
}

fn pop_challenge(key: &str) -> Option<Vec<u8>> {
    let lock = WEBAUTHN_CHALS.get_or_init(|| Mutex::new(HashMap::new()));
    let (chal, ts) = lock.lock().unwrap().remove(key)?;
    if now_secs() - ts > CHALLENGE_TTL_SECONDS {
        return None;
    }
    Some(chal)
}

pub fn begin_passkey_registration(db: &Database, username: &str, headers: &HeaderMap) -> Value {
    let (rp_id, _) = get_rp_info(headers);
    let mut chal = [0u8; 32];
    OsRng.fill_bytes(&mut chal);
    store_challenge(&format!("reg:{}", username), chal.to_vec());

    let existing = db.list_passkeys(username);
    let exclude: Vec<Value> = existing
        .iter()
        .filter_map(|p| {
            let id = p["id"].as_str()?;
            Some(json!({"type": "public-key", "id": id}))
        })
        .collect();

    json!({
        "rp": {"name": "Antigravity Local", "id": rp_id},
        "user": {
            "id": B64U.encode(username.as_bytes()),
            "name": username,
            "displayName": username,
        },
        "challenge": B64U.encode(chal),
        "pubKeyCredParams": [
            {"type": "public-key", "alg": -7},
            {"type": "public-key", "alg": -8},
            {"type": "public-key", "alg": -257},
        ],
        "timeout": 60000,
        "excludeCredentials": exclude,
        "authenticatorSelection": {
            "residentKey": "preferred",
            "userVerification": "preferred",
        },
        "attestation": "none",
    })
}

fn cbor_map_get(map: &[(CborVal, CborVal)], key_int: i128) -> Option<&CborVal> {
    map.iter().find_map(|(k, v)| match k {
        CborVal::Integer(i) if i128::from(*i) == key_int => Some(v),
        _ => None,
    })
}

fn cbor_map_get_str<'a>(map: &'a [(CborVal, CborVal)], key_str: &str) -> Option<&'a CborVal> {
    map.iter().find_map(|(k, v)| match k {
        CborVal::Text(s) if s == key_str => Some(v),
        _ => None,
    })
}

fn decode_b64u_flex(s: &str) -> Result<Vec<u8>> {
    let clean = s.trim().trim_end_matches('=').replace('+', "-").replace('/', "_");
    Ok(B64U.decode(clean.as_bytes())?)
}

fn check_client_data(
    client_data_bytes: &[u8],
    expected_type: &str,
    expected_chal: &[u8],
    #[allow(unused)] _rp_id: &str,
    expected_origin: &str,
) -> Result<()> {
    let cd: Value = serde_json::from_slice(client_data_bytes)?;
    if cd["type"].as_str() != Some(expected_type) {
        anyhow::bail!("Unexpected clientData type");
    }
    let chal_str = cd["challenge"].as_str().ok_or_else(|| anyhow::anyhow!("Missing challenge"))?;
    let chal_bytes = decode_b64u_flex(chal_str)?;
    if !constant_time_eq(&chal_bytes, expected_chal) {
        anyhow::bail!("Challenge mismatch");
    }
    let origin = cd["origin"].as_str().unwrap_or("");
    // v5.3.7 security hardening: exact origin equality (scheme + host + port).
    // The old check passed if only the HOST matched, ignoring scheme/port and
    // trusting client-controlled forwarded headers for the expected origin.
    if origin != expected_origin {
        anyhow::bail!("Origin mismatch ({} vs {})", origin, expected_origin);
    }
    Ok(())
}

pub fn complete_passkey_registration(
    db: &Database,
    username: &str,
    name: &str,
    credential: &Value,
    headers: &HeaderMap,
) -> Result<Value> {
    let expected_chal = pop_challenge(&format!("reg:{}", username))
        .ok_or_else(|| anyhow::anyhow!("Registration challenge expired; try again."))?;
    let (rp_id, origin) = get_rp_info(headers);

    let cd_b64 = credential["response"]["clientDataJSON"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing clientDataJSON"))?;
    let cd_bytes = decode_b64u_flex(cd_b64)?;
    check_client_data(&cd_bytes, "webauthn.create", &expected_chal, &rp_id, &origin)?;

    let att_b64 = credential["response"]["attestationObject"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing attestationObject"))?;
    let att_bytes = decode_b64u_flex(att_b64)?;
    let att_val: CborVal = ciborium::de::from_reader(att_bytes.as_slice())?;
    let att_map = match att_val {
        CborVal::Map(m) => m,
        _ => anyhow::bail!("Invalid attestationObject"),
    };
    let auth_data = match cbor_map_get_str(&att_map, "authData") {
        Some(CborVal::Bytes(b)) => b.clone(),
        _ => anyhow::bail!("Missing authData"),
    };
    if auth_data.len() < 55 {
        anyhow::bail!("authData too short");
    }
    let rp_hash = Sha256::digest(rp_id.as_bytes());
    if !constant_time_eq(&auth_data[..32], &rp_hash) {
        anyhow::bail!("rpIdHash mismatch");
    }
    let flags = auth_data[32];
    if (flags & 0x01) == 0 || (flags & 0x40) == 0 {
        anyhow::bail!("Attested credential data missing");
    }
    let sign_count = u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]) as u64;
    let cred_len = u16::from_be_bytes([auth_data[53], auth_data[54]]) as usize;
    if auth_data.len() < 55 + cred_len {
        anyhow::bail!("Truncated credentialId in authData");
    }
    let cred_id_bytes = &auth_data[55..55 + cred_len];
    let cose_key_bytes = &auth_data[55 + cred_len..];
    if cose_key_bytes.is_empty() {
        anyhow::bail!("Missing COSE public key");
    }
    // Validate COSE key parses cleanly as CBOR map
    let _: CborVal = ciborium::de::from_reader(cose_key_bytes)?;

    let cred_id_b64u = B64U.encode(cred_id_bytes);
    let pub_key_b64u = B64U.encode(cose_key_bytes);
    let transports: Vec<String> = credential["response"]["transports"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();

    db.add_passkey(
        &cred_id_b64u,
        username,
        if name.trim().is_empty() { "Face ID / Passkey" } else { name.trim() },
        &pub_key_b64u,
        sign_count,
        &transports,
    )
}

pub fn begin_passkey_login(db: &Database, username: &str, headers: &HeaderMap) -> Result<Value> {
    let (rp_id, _) = get_rp_info(headers);
    let creds = db.list_passkeys(username);
    if creds.is_empty() {
        anyhow::bail!("No passkeys registered for this account yet.");
    }
    let mut chal = [0u8; 32];
    OsRng.fill_bytes(&mut chal);
    let mut chal_id_b = [0u8; 12];
    OsRng.fill_bytes(&mut chal_id_b);
    let chal_id = hex::encode(chal_id_b);
    store_challenge(&format!("auth:{}", chal_id), chal.to_vec());

    let allow: Vec<Value> = creds
        .iter()
        .filter_map(|c| {
            let id = c["id"].as_str()?;
            Some(json!({"type": "public-key", "id": id, "transports": c["transports"]}))
        })
        .collect();

    Ok(json!({
        "challenge": B64U.encode(chal),
        "timeout": 60000,
        "rpId": rp_id,
        "allowCredentials": allow,
        "userVerification": "preferred",
        "challenge_id": chal_id,
    }))
}

pub fn complete_passkey_login(
    db: &Database,
    username: &str,
    challenge_id: &str,
    credential: &Value,
    headers: &HeaderMap,
) -> Result<String> {
    let expected_chal = pop_challenge(&format!("auth:{}", challenge_id))
        .ok_or_else(|| anyhow::anyhow!("Login challenge expired; try again."))?;
    let cred_id = credential["id"].as_str().unwrap_or("");
    let stored = db
        .get_passkey(cred_id)
        .ok_or_else(|| anyhow::anyhow!("Unknown passkey credential."))?;
    if stored["username"].as_str() != Some(username) {
        anyhow::bail!("Unknown passkey credential.");
    }

    let (rp_id, origin) = get_rp_info(headers);
    let resp = &credential["response"];
    let cd_bytes = decode_b64u_flex(resp["clientDataJSON"].as_str().unwrap_or(""))?;
    check_client_data(&cd_bytes, "webauthn.get", &expected_chal, &rp_id, &origin)?;

    let auth_data = decode_b64u_flex(resp["authenticatorData"].as_str().unwrap_or(""))?;
    if auth_data.len() < 37 {
        anyhow::bail!("authenticatorData too short");
    }
    let rp_hash = Sha256::digest(rp_id.as_bytes());
    if !constant_time_eq(&auth_data[..32], &rp_hash) {
        anyhow::bail!("rpIdHash mismatch");
    }
    if (auth_data[32] & 0x01) == 0 {
        anyhow::bail!("User presence bit missing");
    }
    let new_sign_count = u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]) as u64;
    let prev_sign_count = stored["sign_count"].as_u64().unwrap_or(0);
    if prev_sign_count > 0 && new_sign_count > 0 && new_sign_count <= prev_sign_count {
        anyhow::bail!("Passkey counter regression");
    }

    let sig_bytes = decode_b64u_flex(resp["signature"].as_str().unwrap_or(""))?;
    let pub_key_bytes = decode_b64u_flex(stored["public_key"].as_str().unwrap_or(""))?;
    let cose_val: CborVal = ciborium::de::from_reader(pub_key_bytes.as_slice())?;
    let cose_map = match cose_val {
        CborVal::Map(m) => m,
        _ => anyhow::bail!("Invalid COSE key"),
    };
    let kty = match cbor_map_get(&cose_map, 1) {
        Some(CborVal::Integer(i)) => i128::from(*i),
        _ => anyhow::bail!("Missing COSE kty"),
    };

    let mut signed_msg = Vec::with_capacity(auth_data.len() + 32);
    signed_msg.extend_from_slice(&auth_data);
    signed_msg.extend_from_slice(&Sha256::digest(&cd_bytes));

    if kty == 2 {
        // EC2 P-256 (ES256)
        let x = match cbor_map_get(&cose_map, -2) {
            Some(CborVal::Bytes(b)) => b.as_slice(),
            _ => anyhow::bail!("Missing EC2 X coord"),
        };
        let y = match cbor_map_get(&cose_map, -3) {
            Some(CborVal::Bytes(b)) => b.as_slice(),
            _ => anyhow::bail!("Missing EC2 Y coord"),
        };
        let pt = EncodedPoint::from_affine_coordinates(x.into(), y.into(), false);
        let pk = p256::PublicKey::from_encoded_point(&pt)
            .into_option()
            .ok_or_else(|| anyhow::anyhow!("Invalid P-256 public key"))?;
        let vk = P256Vk::from(pk);
        let sig = P256Sig::from_der(&sig_bytes)
            .or_else(|_| P256Sig::from_slice(&sig_bytes))
            .map_err(|e| anyhow::anyhow!("Invalid ES256 signature: {}", e))?;
        vk.verify(&signed_msg, &sig)
            .map_err(|_| anyhow::anyhow!("Signature verification failed"))?;
    } else if kty == 1 {
        // OKP Ed25519 (EdDSA)
        let x = match cbor_map_get(&cose_map, -2) {
            Some(CborVal::Bytes(b)) => b.as_slice(),
            _ => anyhow::bail!("Missing OKP X coord"),
        };
        let x_arr: [u8; 32] = x.try_into().map_err(|_| anyhow::anyhow!("Invalid Ed25519 key len"))?;
        let vk = EdVk::from_bytes(&x_arr).map_err(|e| anyhow::anyhow!("Invalid Ed25519 key: {}", e))?;
        let sig_arr: [u8; 64] = sig_bytes.as_slice().try_into().map_err(|_| anyhow::anyhow!("Invalid EdDSA sig len"))?;
        let sig = EdSig::from_bytes(&sig_arr);
        vk.verify(&signed_msg, &sig)
            .map_err(|_| anyhow::anyhow!("EdDSA verification failed"))?;
    } else {
        anyhow::bail!("Unsupported passkey algorithm (kty={})", kty);
    }

    db.update_passkey_usage(cred_id, new_sign_count);
    Ok(username.to_string())
}

pub fn initial_password_path(db: &Database) -> PathBuf {
    db.db_dir().join("initial_password.txt")
}
