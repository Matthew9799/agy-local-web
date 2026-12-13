use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use anyhow::{Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use base64::Engine;
use hkdf::Hkdf;
use p256::ecdh::EphemeralSecret;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding};
use p256::{PublicKey, SecretKey};
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use sha2::Sha256;

use crate::db::Database;
use crate::util::{decode_b64u_flex, now_ts};

const VAPID_KEY_SETTING: &str = "vapid_keys";
const PUSH_SUBS_SETTING: &str = "push_subscriptions";
const MAX_AES128GCM_PLAINTEXT: usize = 4096 - 17;

fn valid_subject(sub: Option<&str>) -> String {
    if let Some(s) = sub.map(str::trim).filter(|s| !s.is_empty()) {
        let low = s.to_lowercase();
        if !low.contains("localhost")
            && !s.contains("127.0.0.1")
            && (s.starts_with("mailto:") || s.starts_with("https://"))
        {
            return s.to_string();
        }
    }
    if let Ok(env_sub) = std::env::var("AGY_VAPID_SUBJECT") {
        let t = env_sub.trim();
        let low = t.to_lowercase();
        if !t.is_empty()
            && !low.contains("localhost")
            && !t.contains("127.0.0.1")
            && (t.starts_with("mailto:") || t.starts_with("https://"))
        {
            return t.to_string();
        }
    }
    "mailto:admin@example.com".to_string()
}

pub fn ensure_vapid_keys(db: &Database, origin_host: &str) -> Result<Value> {
    if let Some(mut saved) = db.get_setting(VAPID_KEY_SETTING) {
        if saved["public_key"].as_str().map(|s| !s.is_empty()).unwrap_or(false)
            && saved["private_pem"].as_str().map(|s| !s.is_empty()).unwrap_or(false)
        {
            let cur_sub = saved["subject"].as_str().unwrap_or("");
            if (cur_sub.contains("localhost") || cur_sub.is_empty())
                && !origin_host.is_empty()
                && !origin_host.contains("localhost")
                && !origin_host.contains("127.0.0.1")
            {
                let host_only = origin_host.split(':').next().unwrap_or(origin_host);
                saved["subject"] = json!(format!("https://{}", host_only));
                let _ = db.set_setting(VAPID_KEY_SETTING, &saved);
            }
            return Ok(saved);
        }
    }

    let sk = SecretKey::random(&mut OsRng);
    let priv_pem = sk.to_pkcs8_pem(LineEnding::LF)?.to_string();
    let pub_pt = sk.public_key().to_encoded_point(false);
    let pub_b64 = B64U.encode(pub_pt.as_bytes());
    let default_sub = if !origin_host.is_empty()
        && !origin_host.contains("localhost")
        && !origin_host.contains("127.0.0.1")
    {
        format!(
            "https://{}",
            origin_host.split(':').next().unwrap_or(origin_host)
        )
    } else {
        "mailto:admin@example.com".to_string()
    };
    let keys = json!({
        "public_key": pub_b64,
        "private_pem": priv_pem,
        "subject": valid_subject(Some(&default_sub)),
    });
    db.set_setting(VAPID_KEY_SETTING, &keys)?;
    Ok(keys)
}

pub fn get_public_key(db: &Database, origin_host: &str) -> String {
    ensure_vapid_keys(db, origin_host)
        .ok()
        .and_then(|v| v["public_key"].as_str().map(String::from))
        .unwrap_or_default()
}

pub fn list_subscriptions(db: &Database) -> Vec<Value> {
    db.get_setting(PUSH_SUBS_SETTING)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s["endpoint"].as_str().map(|e| !e.is_empty()).unwrap_or(false))
        .collect()
}

pub fn add_subscription(
    db: &Database,
    sub: &Value,
    user_agent: &str,
    origin_host: &str,
) -> Result<Vec<Value>> {
    let endpoint = sub["endpoint"].as_str().unwrap_or("").trim().to_string();
    if endpoint.is_empty() {
        anyhow::bail!("Missing push subscription endpoint");
    }
    let p256dh = sub["keys"]["p256dh"].as_str().unwrap_or("").trim().to_string();
    let auth = sub["keys"]["auth"].as_str().unwrap_or("").trim().to_string();
    if p256dh.is_empty() || auth.is_empty() {
        anyhow::bail!("Missing push subscription keys (p256dh / auth)");
    }
    let _ = ensure_vapid_keys(db, origin_host);
    let mut subs: Vec<Value> = list_subscriptions(db)
        .into_iter()
        .filter(|s| s["endpoint"].as_str() != Some(&endpoint))
        .collect();
    subs.push(json!({
        "endpoint": endpoint,
        "keys": {"p256dh": p256dh, "auth": auth},
        "user_agent": user_agent.chars().take(120).collect::<String>(),
        "created_at": now_ts(),
    }));
    db.set_setting(PUSH_SUBS_SETTING, &Value::Array(subs.clone()))?;
    Ok(subs)
}

pub fn remove_subscription(db: &Database, endpoint: &str) -> Vec<Value> {
    let subs: Vec<Value> = list_subscriptions(db)
        .into_iter()
        .filter(|s| s["endpoint"].as_str() != Some(endpoint))
        .collect();
    let _ = db.set_setting(PUSH_SUBS_SETTING, &Value::Array(subs.clone()));
    subs
}

/// Encrypt payload using RFC 8291 (`aes128gcm`) Web Push Content-Encoding.
pub fn encrypt_webpush_aes128gcm(
    ua_pub_b64: &str,
    auth_b64: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    if plaintext.len() > MAX_AES128GCM_PLAINTEXT {
        anyhow::bail!("Web push payload exceeds single-record limit ({} bytes)", MAX_AES128GCM_PLAINTEXT);
    }
    let ua_pub_bytes = decode_b64u_flex(ua_pub_b64)?;
    let auth_secret = decode_b64u_flex(auth_b64)?;
    let ua_pub = PublicKey::from_sec1_bytes(&ua_pub_bytes).context("invalid subscriber p256dh key")?;

    let eph_sk = EphemeralSecret::random(&mut OsRng);
    let eph_pub_bytes = PublicKey::from(&eph_sk)
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    let shared = eph_sk.diffie_hellman(&ua_pub);

    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);

    let hk_auth = Hkdf::<Sha256>::new(Some(&auth_secret), shared.raw_secret_bytes());
    let mut key_info = Vec::with_capacity(14 + ua_pub_bytes.len() + eph_pub_bytes.len());
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(&ua_pub_bytes);
    key_info.extend_from_slice(&eph_pub_bytes);
    let mut ikm = [0u8; 32];
    hk_auth
        .expand(&key_info, &mut ikm)
        .map_err(|_| anyhow::anyhow!("hkdf expand ikm failed"))?;

    let hk_ce = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0u8; 16];
    hk_ce
        .expand(b"Content-Encoding: aes128gcm\x00", &mut cek)
        .map_err(|_| anyhow::anyhow!("hkdf expand cek failed"))?;
    let mut nonce_bytes = [0u8; 12];
    hk_ce
        .expand(b"Content-Encoding: nonce\x00", &mut nonce_bytes)
        .map_err(|_| anyhow::anyhow!("hkdf expand nonce failed"))?;

    let mut record = Vec::with_capacity(plaintext.len() + 1);
    record.extend_from_slice(plaintext);
    record.push(0x02);

    let cipher = Aes128Gcm::new_from_slice(&cek)?;
    #[allow(deprecated)]
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), &record[..])
        .map_err(|_| anyhow::anyhow!("aes128gcm encrypt failed"))?;

    let mut body = Vec::with_capacity(21 + eph_pub_bytes.len() + ciphertext.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&4096u32.to_be_bytes());
    body.push(eph_pub_bytes.len() as u8);
    body.extend_from_slice(&eph_pub_bytes);
    body.extend_from_slice(&ciphertext);
    Ok(body)
}

fn sign_vapid_jwt(signing_key: &SigningKey, aud: &str, sub: &str) -> Result<String> {
    let exp = (now_ts() as u64) + 12 * 3600;
    let hdr = B64U.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = json!({"aud": aud, "exp": exp, "sub": sub});
    let pay = B64U.encode(serde_json::to_vec(&claims)?);
    let signing_input = format!("{}.{}", hdr, pay);
    let sig: Signature = signing_key.sign(signing_input.as_bytes());
    let sig_b64 = B64U.encode(sig.to_bytes());
    Ok(format!("{}.{}", signing_input, sig_b64))
}

fn endpoint_origin(endpoint: &str) -> String {
    if let Some((scheme, rest)) = endpoint.split_once("://") {
        let host = rest.split('/').next().unwrap_or("");
        format!("{}://{}", scheme, host)
    } else {
        endpoint.to_string()
    }
}

enum DeliveryOutcome {
    Sent,
    Stale(String, String),
    Failed(String),
}

async fn deliver_single_push(
    client: &reqwest::Client,
    signing_key: &SigningKey,
    pub_key: &str,
    sub_claim: &str,
    payload_bytes: &[u8],
    sub: &Value,
) -> DeliveryOutcome {
    let endpoint = sub["endpoint"].as_str().unwrap_or("");
    let p256dh = sub["keys"]["p256dh"].as_str().unwrap_or("");
    let auth = sub["keys"]["auth"].as_str().unwrap_or("");
    if endpoint.is_empty() || p256dh.is_empty() || auth.is_empty() {
        return DeliveryOutcome::Failed("Missing subscription fields".to_string());
    }
    let encrypted = match encrypt_webpush_aes128gcm(p256dh, auth, payload_bytes) {
        Ok(b) => b,
        Err(e) => return DeliveryOutcome::Failed(e.to_string()),
    };
    let aud = endpoint_origin(endpoint);
    let jwt = match sign_vapid_jwt(signing_key, &aud, sub_claim) {
        Ok(j) => j,
        Err(e) => return DeliveryOutcome::Failed(e.to_string()),
    };
    let auth_hdr = format!("vapid t={}, k={}", jwt, pub_key);
    match client
        .post(endpoint)
        .timeout(Duration::from_secs(10))
        .header("Authorization", auth_hdr)
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("TTL", "300")
        .body(encrypted)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => DeliveryOutcome::Sent,
        Ok(r) => {
            let code = r.status().as_u16();
            let txt = r.text().await.unwrap_or_default();
            let err = format!(
                "HTTP {}: {}",
                code,
                txt.chars().take(160).collect::<String>()
            );
            if code == 404 || code == 410 {
                DeliveryOutcome::Stale(endpoint.to_string(), err)
            } else {
                DeliveryOutcome::Failed(err)
            }
        }
        Err(e) => DeliveryOutcome::Failed(e.to_string().chars().take(160).collect()),
    }
}

pub async fn send_push(
    db: &Database,
    client: &reqwest::Client,
    title: &str,
    body: &str,
    url: &str,
    tag: &str,
    origin_host: &str,
) -> Value {
    let subs = list_subscriptions(db);
    if subs.is_empty() {
        return json!({"sent": 0, "failed": 0, "pruned": 0, "error": Value::Null});
    }
    let vapid = match ensure_vapid_keys(db, origin_host) {
        Ok(k) => k,
        Err(e) => return json!({"sent": 0, "failed": 1, "pruned": 0, "error": e.to_string()}),
    };
    let priv_pem = vapid["private_pem"].as_str().unwrap_or("");
    let sk = match SecretKey::from_pkcs8_pem(priv_pem) {
        Ok(k) => k,
        Err(e) => {
            return json!({"sent": 0, "failed": 1, "pruned": 0, "error": format!("invalid VAPID private_pem: {e}")})
        }
    };
    let signing_key = SigningKey::from(sk);
    let pub_key = vapid["public_key"].as_str().unwrap_or("");
    let sub_claim = valid_subject(vapid["subject"].as_str());

    let payload = json!({
        "title": title.chars().take(100).collect::<String>(),
        "body": body.chars().take(240).collect::<String>(),
        "url": url,
        "tag": tag,
    });
    let payload_bytes = serde_json::to_vec(&payload).unwrap_or_default();

    let futs = subs.iter().map(|s| {
        deliver_single_push(
            client,
            &signing_key,
            pub_key,
            &sub_claim,
            &payload_bytes,
            s,
        )
    });
    let outcomes = futures_util::future::join_all(futs).await;

    let mut sent = 0u64;
    let mut failed = 0u64;
    let mut last_err: Option<String> = None;
    let mut stale_endpoints = Vec::new();
    for o in outcomes {
        match o {
            DeliveryOutcome::Sent => sent += 1,
            DeliveryOutcome::Stale(ep, err) => {
                failed += 1;
                last_err = Some(err);
                stale_endpoints.push(ep);
            }
            DeliveryOutcome::Failed(err) => {
                failed += 1;
                last_err = Some(err);
            }
        }
    }

    let pruned = stale_endpoints.len();
    if !stale_endpoints.is_empty() {
        let kept: Vec<Value> = list_subscriptions(db)
            .into_iter()
            .filter(|s| {
                let ep = s["endpoint"].as_str().unwrap_or("");
                !stale_endpoints.iter().any(|st| st == ep)
            })
            .collect();
        let _ = db.set_setting(PUSH_SUBS_SETTING, &Value::Array(kept));
    }

    json!({
        "sent": sent,
        "failed": failed,
        "pruned": pruned,
        "error": last_err,
    })
}
