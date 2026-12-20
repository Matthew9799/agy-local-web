use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use axum::http::HeaderMap;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use base64::Engine;
use ciborium::value::Value as CborVal;
use ed25519_dalek::{Signature as EdSig, Verifier as EdVerifier, VerifyingKey as EdVk};
use p256::ecdsa::{Signature as P256Sig, VerifyingKey as P256Vk};
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::constant_time_eq;
use crate::db::Database;
use crate::util::{decode_b64u_flex, lock_unpoison, now_ts};

const CHALLENGE_TTL_SECONDS: f64 = 300.0;
const MAX_CHALLENGES: usize = 512;

#[derive(Clone)]
struct WebauthnChal {
    chal: Vec<u8>,
    username: String,
    rp_id: String,
    origin: String,
    ts: f64,
}
static WEBAUTHN_REG_CHALS: OnceLock<Mutex<HashMap<String, WebauthnChal>>> = OnceLock::new();
static WEBAUTHN_AUTH_CHALS: OnceLock<Mutex<HashMap<String, WebauthnChal>>> = OnceLock::new();

pub(super) fn clear_challenges() {
    if let Some(m) = WEBAUTHN_REG_CHALS.get() {
        lock_unpoison(m).clear();
    }
    if let Some(m) = WEBAUTHN_AUTH_CHALS.get() {
        lock_unpoison(m).clear();
    }
}

/// Extract bare hostname from a `Host` or origin authority string (handling IPv4,
/// domain names, and `[IPv6]:port` literals without mistaking portless domains for localhost).
fn extract_host_only(authority: &str) -> String {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return "localhost".to_string();
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ip6, _)) = rest.split_once(']') {
            return ip6.trim().to_ascii_lowercase();
        }
    }
    if let Some((h, port)) = trimmed.rsplit_once(':') {
        if !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
            return h.trim().to_ascii_lowercase();
        }
    }
    trimmed.to_ascii_lowercase()
}

fn validated_host_header(raw_host: &str) -> String {
    let trimmed = raw_host.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '@'))
    {
        return "localhost".to_string();
    }
    let Ok(parsed) = reqwest::Url::parse(&format!("http://{trimmed}")) else {
        return "localhost".to_string();
    };
    if parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host_str().is_none()
    {
        return "localhost".to_string();
    }
    trimmed.to_string()
}

/// v5.3.7 security hardening: rp_id and the expected origin are derived from
/// `AGY_WEB_ORIGIN` or the *server-side* `Host` header only (never client-supplied
/// `X-Forwarded-Host` / `X-Forwarded-Proto`).
pub fn get_rp_info(headers: &HeaderMap) -> (String, String) {
    if let Ok(pinned) = std::env::var("AGY_WEB_ORIGIN") {
        let t = pinned.trim().trim_end_matches('/');
        if !t.is_empty() {
            if let Ok(parsed) = reqwest::Url::parse(t) {
                if matches!(parsed.scheme(), "http" | "https")
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
                {
                    if let Some(host) = parsed.host_str() {
                        let rp_id = host.trim_matches(['[', ']']).to_ascii_lowercase();
                        return (rp_id, parsed.origin().ascii_serialization());
                    }
                }
            }
            let auth = t
                .trim_start_matches("https://")
                .trim_start_matches("http://");
            let rp_id = extract_host_only(auth.split('/').next().unwrap_or(auth));
            return (rp_id, t.to_string());
        }
    }
    let raw_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let host = validated_host_header(raw_host);
    let rp_id = extract_host_only(&host);
    let proto = if matches!(rp_id.as_str(), "localhost" | "127.0.0.1" | "::1") {
        "http"
    } else {
        "https"
    };
    let origin = format!("{}://{}", proto, host);
    (rp_id, origin)
}

#[cfg(test)]
fn is_loopback_request(headers: &HeaderMap) -> bool {
    let raw = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let host = validated_host_header(raw);
    matches!(
        extract_host_only(&host).as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

fn store_challenge_in(
    store: &OnceLock<Mutex<HashMap<String, WebauthnChal>>>,
    key: &str,
    chal: Vec<u8>,
    username: &str,
    rp_id: &str,
    origin: &str,
) {
    let now = now_ts();
    let lock = store.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock_unpoison(lock);
    map.retain(|_, c| now - c.ts <= CHALLENGE_TTL_SECONDS);
    if map.len() >= MAX_CHALLENGES {
        if let Some(oldest_key) = map
            .iter()
            .min_by(|a, b| {
                a.1.ts
                    .partial_cmp(&b.1.ts)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        }
    }
    map.insert(
        key.to_string(),
        WebauthnChal {
            chal,
            username: username.to_string(),
            rp_id: rp_id.to_string(),
            origin: origin.to_string(),
            ts: now,
        },
    );
}

fn pop_challenge_in(
    store: &OnceLock<Mutex<HashMap<String, WebauthnChal>>>,
    key: &str,
) -> Option<WebauthnChal> {
    let lock = store.get_or_init(|| Mutex::new(HashMap::new()));
    let entry = lock_unpoison(lock).remove(key)?;
    if now_ts() - entry.ts > CHALLENGE_TTL_SECONDS {
        return None;
    }
    Some(entry)
}

pub fn begin_passkey_registration(db: &Database, username: &str, headers: &HeaderMap) -> Value {
    let (rp_id, origin) = get_rp_info(headers);
    let mut chal = [0u8; 32];
    OsRng.fill_bytes(&mut chal);
    store_challenge_in(
        &WEBAUTHN_REG_CHALS,
        &format!("reg:{}", username),
        chal.to_vec(),
        username,
        &rp_id,
        &origin,
    );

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

enum ParsedCoseKey {
    Es256(P256Vk),
    EdDsa(EdVk),
}

fn parse_cose_public_key(cose_bytes: &[u8]) -> Result<(ParsedCoseKey, usize)> {
    let mut cursor = std::io::Cursor::new(cose_bytes);
    let cose_val: CborVal = ciborium::de::from_reader(&mut cursor)?;
    let consumed = cursor.position() as usize;
    let cose_map = match cose_val {
        CborVal::Map(m) => m,
        _ => anyhow::bail!("Invalid COSE key"),
    };
    let kty = match cbor_map_get(&cose_map, 1) {
        Some(CborVal::Integer(i)) => i128::from(*i),
        _ => anyhow::bail!("Missing COSE kty"),
    };
    let alg = cbor_map_get(&cose_map, 3).and_then(|v| match v {
        CborVal::Integer(i) => Some(i128::from(*i)),
        _ => None,
    });
    let crv = cbor_map_get(&cose_map, -1).and_then(|v| match v {
        CborVal::Integer(i) => Some(i128::from(*i)),
        _ => None,
    });
    match kty {
        2 => {
            if alg != Some(-7) {
                anyhow::bail!("Unsupported EC2 COSE alg ({alg:?})");
            }
            if crv != Some(1) {
                anyhow::bail!("Unsupported EC2 COSE crv ({crv:?})");
            }
            let x = match cbor_map_get(&cose_map, -2) {
                Some(CborVal::Bytes(b)) if b.len() == 32 => b.as_slice(),
                _ => anyhow::bail!("Invalid EC2 P-256 X coord"),
            };
            let y = match cbor_map_get(&cose_map, -3) {
                Some(CborVal::Bytes(b)) if b.len() == 32 => b.as_slice(),
                _ => anyhow::bail!("Invalid EC2 P-256 Y coord"),
            };
            // v5.5.0 (p256 0.14 / elliptic-curve 0.14): from_sec1_bytes remains
            // available; feed the uncompressed 0x04||X||Y SEC1 encoding directly
            // (strict on-curve validation, replaces from_encoded_point).
            let mut sec1 = Vec::with_capacity(65);
            sec1.push(0x04);
            sec1.extend_from_slice(x);
            sec1.extend_from_slice(y);
            let pk = p256::PublicKey::from_sec1_bytes(&sec1)
                .map_err(|_| anyhow::anyhow!("Invalid P-256 public key"))?;
            Ok((ParsedCoseKey::Es256(P256Vk::from(pk)), consumed))
        }
        1 => {
            if alg != Some(-8) {
                anyhow::bail!("Unsupported OKP COSE alg ({alg:?})");
            }
            if crv != Some(6) {
                anyhow::bail!("Unsupported OKP COSE crv ({crv:?})");
            }
            let x = match cbor_map_get(&cose_map, -2) {
                Some(CborVal::Bytes(b)) if b.len() == 32 => b.as_slice(),
                _ => anyhow::bail!("Invalid OKP Ed25519 X coord"),
            };
            let arr: [u8; 32] = x.try_into()?;
            let vk = EdVk::from_bytes(&arr)
                .map_err(|e| anyhow::anyhow!("Invalid Ed25519 key: {}", e))?;
            Ok((ParsedCoseKey::EdDsa(vk), consumed))
        }
        _ => anyhow::bail!("Unsupported passkey algorithm (kty={})", kty),
    }
}

fn validate_cose_key(cose_bytes: &[u8]) -> Result<usize> {
    let (_, consumed) = parse_cose_public_key(cose_bytes)?;
    Ok(consumed)
}

fn check_client_data(
    client_data_bytes: &[u8],
    expected_type: &str,
    expected_chal: &[u8],
    expected_origin: &str,
) -> Result<()> {
    let cd: Value = serde_json::from_slice(client_data_bytes)?;
    if cd["type"].as_str() != Some(expected_type) {
        anyhow::bail!("Unexpected clientData type");
    }
    if cd.get("crossOrigin").and_then(|v| v.as_bool()) == Some(true) {
        anyhow::bail!("Cross-origin WebAuthn request rejected");
    }
    let chal_str = cd["challenge"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing challenge"))?;
    let chal_bytes = decode_b64u_flex(chal_str)?;
    if !constant_time_eq(&chal_bytes, expected_chal) {
        anyhow::bail!("Challenge mismatch");
    }
    let origin = cd["origin"].as_str().unwrap_or("");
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
    _headers: &HeaderMap,
) -> Result<Value> {
    let chal_entry = pop_challenge_in(&WEBAUTHN_REG_CHALS, &format!("reg:{}", username))
        .ok_or_else(|| anyhow::anyhow!("Registration challenge expired; try again."))?;
    let expected_chal = chal_entry.chal;
    let rp_id = chal_entry.rp_id;
    let origin = chal_entry.origin;

    let cd_b64 = credential["response"]["clientDataJSON"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing clientDataJSON"))?;
    let cd_bytes = decode_b64u_flex(cd_b64)?;
    check_client_data(&cd_bytes, "webauthn.create", &expected_chal, &origin)?;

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
    let sign_count =
        u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]) as u64;
    let cred_len = u16::from_be_bytes([auth_data[53], auth_data[54]]) as usize;
    if cred_len == 0 || cred_len > 1023 {
        anyhow::bail!("Invalid credentialId length in authData");
    }
    if auth_data.len() < 55 + cred_len {
        anyhow::bail!("Truncated credentialId in authData");
    }
    let cred_id_bytes = &auth_data[55..55 + cred_len];
    let cose_rest = &auth_data[55 + cred_len..];
    if cose_rest.is_empty() {
        anyhow::bail!("Missing COSE public key");
    }
    let cose_len = validate_cose_key(cose_rest)?;
    if (flags & 0x80) == 0 && cose_len != cose_rest.len() {
        anyhow::bail!("Unexpected trailing bytes after COSE public key");
    }
    let cose_key_bytes = &cose_rest[..cose_len];

    let cred_id_b64u = B64U.encode(cred_id_bytes);
    let pub_key_b64u = B64U.encode(cose_key_bytes);
    let transports: Vec<String> = credential["response"]["transports"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    db.add_passkey(
        &cred_id_b64u,
        username,
        if name.trim().is_empty() {
            "Face ID / Passkey"
        } else {
            name.trim()
        },
        &pub_key_b64u,
        sign_count,
        &transports,
    )
}

pub fn begin_passkey_login(db: &Database, username: &str, headers: &HeaderMap) -> Result<Value> {
    let (rp_id, origin) = get_rp_info(headers);
    let creds = db.list_passkeys(username);
    if creds.is_empty() {
        anyhow::bail!("No passkeys registered for this account yet.");
    }
    let mut chal = [0u8; 32];
    OsRng.fill_bytes(&mut chal);
    let mut chal_id_b = [0u8; 12];
    OsRng.fill_bytes(&mut chal_id_b);
    let chal_id = hex::encode(chal_id_b);
    store_challenge_in(
        &WEBAUTHN_AUTH_CHALS,
        &format!("auth:{}", chal_id),
        chal.to_vec(),
        username,
        &rp_id,
        &origin,
    );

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
        "userVerification": "required",
        "challenge_id": chal_id,
    }))
}

pub fn complete_passkey_login(
    db: &Database,
    username: &str,
    challenge_id: &str,
    credential: &Value,
    _headers: &HeaderMap,
) -> Result<String> {
    let chal_entry = pop_challenge_in(&WEBAUTHN_AUTH_CHALS, &format!("auth:{}", challenge_id))
        .ok_or_else(|| anyhow::anyhow!("Login challenge expired; try again."))?;
    if !chal_entry.username.is_empty() && chal_entry.username != username {
        anyhow::bail!("Login challenge user mismatch.");
    }
    let expected_chal = chal_entry.chal;
    let rp_id = chal_entry.rp_id;
    let origin = chal_entry.origin;
    let cred_id = credential["id"].as_str().unwrap_or("");
    let stored = db
        .get_passkey(cred_id)
        .ok_or_else(|| anyhow::anyhow!("Unknown passkey credential."))?;
    if stored["username"].as_str() != Some(username) {
        anyhow::bail!("Unknown passkey credential.");
    }

    let resp = &credential["response"];
    let cd_bytes = decode_b64u_flex(resp["clientDataJSON"].as_str().unwrap_or(""))?;
    check_client_data(&cd_bytes, "webauthn.get", &expected_chal, &origin)?;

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
    if db.is_user_disabled(username) {
        anyhow::bail!("Account is disabled.");
    }
    if crate::auth::is_user_totp_enabled(db, username) && (auth_data[32] & 0x04) == 0 {
        anyhow::bail!("User verification required when 2FA is enabled");
    }
    let new_sign_count =
        u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]) as u64;
    let prev_sign_count = stored["sign_count"].as_u64().unwrap_or(0);
    if (prev_sign_count > 0 || new_sign_count > 0) && new_sign_count <= prev_sign_count {
        anyhow::bail!("Passkey counter regression");
    }

    let sig_bytes = decode_b64u_flex(resp["signature"].as_str().unwrap_or(""))?;
    let pub_key_bytes = decode_b64u_flex(stored["public_key"].as_str().unwrap_or(""))?;
    let (parsed_key, _) = parse_cose_public_key(&pub_key_bytes)?;

    let mut signed_msg = Vec::with_capacity(auth_data.len() + 32);
    signed_msg.extend_from_slice(&auth_data);
    signed_msg.extend_from_slice(&Sha256::digest(&cd_bytes));

    match parsed_key {
        ParsedCoseKey::Es256(vk) => {
            let sig = P256Sig::from_der(&sig_bytes)
                .or_else(|_| P256Sig::from_slice(&sig_bytes))
                .map_err(|_| anyhow::anyhow!("Invalid ES256 signature"))?;
            vk.verify(&signed_msg, &sig)
                .map_err(|_| anyhow::anyhow!("Signature verification failed"))?;
        }
        ParsedCoseKey::EdDsa(vk) => {
            let sig_arr: [u8; 64] = sig_bytes
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("Invalid EdDSA sig len"))?;
            let sig = EdSig::from_bytes(&sig_arr);
            vk.verify(&signed_msg, &sig)
                .map_err(|_| anyhow::anyhow!("EdDSA verification failed"))?;
        }
    }

    match db.update_passkey_usage(cred_id, new_sign_count as i64) {
        Ok(true) => Ok(username.to_string()),
        Ok(false) => anyhow::bail!("Passkey counter update rejected (concurrent replay)"),
        Err(e) => anyhow::bail!("Failed to update passkey usage: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn loopback_and_origin_extraction_handles_portless_domains_and_ipv6() {
        let mut h_domain = HeaderMap::new();
        h_domain.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("agy.example.com"),
        );
        assert!(!is_loopback_request(&h_domain));
        assert_eq!(
            get_rp_info(&h_domain),
            (
                "agy.example.com".to_string(),
                "https://agy.example.com".to_string()
            )
        );

        let mut h_local = HeaderMap::new();
        h_local.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("127.0.0.1:8090"),
        );
        assert!(is_loopback_request(&h_local));
        assert_eq!(
            get_rp_info(&h_local),
            ("127.0.0.1".to_string(), "http://127.0.0.1:8090".to_string())
        );

        let mut h_v6 = HeaderMap::new();
        h_v6.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("[::1]:8090"),
        );
        assert!(is_loopback_request(&h_v6));
        assert_eq!(
            get_rp_info(&h_v6),
            ("::1".to_string(), "http://[::1]:8090".to_string())
        );
    }

    #[test]
    fn validate_cose_key_rejects_short_p256_coords_without_panic() {
        let bad = CborVal::Map(vec![
            (CborVal::Integer(1.into()), CborVal::Integer(2.into())),
            (CborVal::Integer((-2).into()), CborVal::Bytes(vec![1, 2, 3])),
            (CborVal::Integer((-3).into()), CborVal::Bytes(vec![4, 5, 6])),
        ]);
        let mut raw = Vec::new();
        ciborium::ser::into_writer(&bad, &mut raw).unwrap();
        assert!(validate_cose_key(&raw).is_err());
    }
}
