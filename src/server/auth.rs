//! Authentication, sessions, password management, TOTP 2FA, and WebAuthn passkey routes.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use axum::extract::{ConnectInfo, Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::get_gemini_api_key;
use crate::auth::{
    begin_passkey_login, begin_passkey_registration, build_totp_uri, check_login_rate_limit,
    clear_login_failures, complete_passkey_login, complete_passkey_registration,
    create_session_token, extract_session_token, generate_totp_secret, get_client_ip,
    get_default_username, get_rp_info, get_user_totp_pending, get_user_totp_secret, hash_password,
    is_registration_enabled, is_user_totp_enabled, record_login_failure, render_qr_svg,
    set_user_password, verify_password, verify_session_token, verify_totp_code_for_db,
    SESSION_COOKIE_NAME, SESSION_TTL_SECONDS,
};
use crate::db::{normalize_role, normalize_username, ROLE_ROOT, ROLE_USER};
use crate::util::{env_truthy, lock_unpoison};
use crate::AppState;

use super::common::{api_err, require_root, sess_sid, sess_user, ApiErr, AuthSession};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/config", get(auth_config_handler))
        .route("/api/auth/register", post(register_handler))
        .route("/api/auth/login", post(login_handler))
        .route("/api/auth/logout", post(logout_handler))
        .route("/api/auth/me", get(auth_me_handler))
        .route(
            "/api/admin/users",
            get(admin_list_users_handler).post(admin_create_user_handler),
        )
        .route(
            "/api/admin/users/:username",
            axum::routing::patch(admin_update_user_handler).delete(admin_delete_user_handler),
        )
        .route(
            "/api/admin/registration",
            axum::routing::put(admin_set_registration_handler),
        )
        .route("/api/admin/db-status", get(admin_db_status_handler))
        .route("/api/auth/sessions", get(list_sessions_handler))
        .route("/api/auth/sessions/:sid", delete(revoke_session_handler))
        .route(
            "/api/auth/sessions/revoke-others",
            post(revoke_other_sessions_handler),
        )
        .route("/api/auth/change-password", post(change_password_handler))
        .route("/api/auth/totp/status", get(totp_status_handler))
        .route("/api/auth/totp/setup", post(totp_setup_handler))
        .route("/api/auth/totp/enable", post(totp_enable_handler))
        .route("/api/auth/totp/disable", post(totp_disable_handler))
        .route("/api/auth/passkeys", get(list_passkeys_handler))
        .route(
            "/api/auth/passkeys/register/begin",
            post(passkey_reg_begin_handler),
        )
        .route(
            "/api/auth/passkeys/register/complete",
            post(passkey_reg_complete_handler),
        )
        .route(
            "/api/auth/passkeys/:cred_id",
            delete(delete_passkey_handler),
        )
        .route(
            "/api/auth/passkeys/login/begin",
            post(passkey_login_begin_handler),
        )
        .route(
            "/api/auth/passkeys/login/complete",
            post(passkey_login_complete_handler),
        )
        // Exact v4.2.7 /api/security/* and /api/auth/passkey/* route aliases.
        // DEPRECATION NOTE (review fix v5.5.9 P3-5): these are compatibility
        // shims only — the canonical surface is /api/auth/* (and
        // /api/auth/passkeys/*). They are kept for old bookmarks/scripts and
        // should be removed in a future major release; do not add new callers.
        .route("/api/security/sessions", get(list_sessions_handler))
        .route(
            "/api/security/sessions/:sid",
            delete(revoke_session_handler),
        )
        .route(
            "/api/security/sessions/revoke-others",
            post(revoke_other_sessions_handler),
        )
        .route("/api/security/password", post(change_password_handler))
        .route("/api/security/totp/status", get(totp_status_handler))
        .route("/api/security/totp/setup", post(totp_setup_handler))
        .route("/api/security/totp/enable", post(totp_enable_handler))
        .route("/api/security/totp/disable", post(totp_disable_handler))
        .route("/api/security/passkeys", get(list_passkeys_handler))
        .route(
            "/api/security/passkeys/:cred_id",
            delete(delete_passkey_handler),
        )
        .route(
            "/api/auth/passkey/login/options",
            post(passkey_login_begin_handler),
        )
        .route(
            "/api/auth/passkey/login/verify",
            post(passkey_login_complete_handler),
        )
        .route(
            "/api/auth/passkey/register/options",
            post(passkey_reg_begin_handler),
        )
        .route(
            "/api/auth/passkey/register/verify",
            post(passkey_reg_complete_handler),
        )
}

static PASSKEY_BEGIN_RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    OnceLock::new();
static REGISTER_RATE_LIMIT: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();

fn check_register_rate_limit(ip: &str) -> Result<(), u64> {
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

fn check_passkey_begin_rate_limit(ip: &str) -> Result<(), u64> {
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

fn cookie_secure_suffix(headers: &HeaderMap) -> &'static str {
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

fn set_session_cookie_header(token: &str, headers: &HeaderMap) -> HeaderValue {
    let secure = cookie_secure_suffix(headers);
    let val = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECONDS}{secure}"
    );
    HeaderValue::from_str(&val).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn clear_session_cookie_header(headers: &HeaderMap) -> HeaderValue {
    let secure = cookie_secure_suffix(headers);
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}"
    ))
    .unwrap()
}

fn user_is_root(db: &crate::db::Database, username: &str) -> bool {
    db.is_user_root(username)
}

async fn auth_config_handler(State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "registration_enabled": is_registration_enabled(&st.db),
    }))
}

#[derive(Deserialize)]
struct RegisterReq {
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
}

async fn register_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<RegisterReq>,
) -> Result<Response, ApiErr> {
    if !is_registration_enabled(&st.db) {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "Registration is disabled by the administrator.",
        ));
    }
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many requests. Try again in {wait}s."),
        ));
    }
    if let Err(wait) = check_register_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many registrations from this IP. Try again in {wait}s."),
        ));
    }
    let uname = normalize_username(&body.username)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    let pw_len = body.password.chars().count();
    if !(8..=1024).contains(&pw_len) {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Password must be between 8 and 1024 characters",
        ));
    }
    let pw = body.password.clone();
    let pw_hash = tokio::task::spawn_blocking(move || hash_password(&pw))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let display = body.display_name.trim().to_string();
    st.db
        .create_user(&uname, &display, &pw_hash, ROLE_USER)
        .map_err(|e| {
            let msg = e.to_string();
            let status = if msg.contains("already exists") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            api_err(status, msg)
        })?;
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (token, _sid) = create_session_token(&st.db, &uname, &ip, ua)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut resp = (
        StatusCode::CREATED,
        Json(json!({
            "ok": true,
            "username": uname,
            "role": ROLE_USER,
            "is_root": false,
            "totp_enabled": false,
        })),
    )
        .into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        set_session_cookie_header(&token, &headers),
    );
    Ok(resp)
}

#[derive(Deserialize)]
struct LoginReq {
    username: String,
    password: String,
    #[serde(default)]
    totp_code: Option<String>,
}

async fn login_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LoginReq>,
) -> Result<Response, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed login attempts. Try again in {wait}s."),
        ));
    }
    let uname = body.username.trim().to_ascii_lowercase();
    let pw = body.password.clone();
    let db_chk = st.db.clone();
    let uname_chk = uname.clone();
    let pw_ok = tokio::task::spawn_blocking(move || verify_password(&db_chk, &uname_chk, &pw))
        .await
        .unwrap_or(false);
    if !pw_ok {
        record_login_failure(&ip);
        return Err(api_err(
            StatusCode::UNAUTHORIZED,
            "Invalid username or password",
        ));
    }
    if is_user_totp_enabled(&st.db, &uname) {
        let code = body.totp_code.as_deref().unwrap_or("").trim();
        if code.is_empty() {
            return Ok((
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Authenticator 2FA code required", "totp_required": true})),
            )
                .into_response());
        }
        let secret = get_user_totp_secret(&st.db, &uname);
        if !verify_totp_code_for_db(&st.db, &secret, code, 1, true) {
            record_login_failure(&ip);
            return Ok((
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Invalid 2FA code", "totp_required": true})),
            )
                .into_response());
        }
    }
    clear_login_failures(&ip);
    // Preserve canonical username casing stored in `users` (fallback to trimmed input).
    let canonical_user = st
        .db
        .get_user_auth(&uname)
        .and_then(|u| u["username"].as_str().map(String::from))
        .unwrap_or_else(|| body.username.trim().to_string());
    st.db.update_user_last_login(&canonical_user);
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (token, _sid) = create_session_token(&st.db, &canonical_user, &ip, ua)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let is_root = user_is_root(&st.db, &canonical_user);
    let role = if is_root { ROLE_ROOT } else { ROLE_USER };
    let mut resp = Json(json!({
        "ok": true,
        "username": canonical_user,
        "role": role,
        "is_root": is_root,
        "totp_enabled": is_user_totp_enabled(&st.db, &canonical_user),
    }))
    .into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        set_session_cookie_header(&token, &headers),
    );
    Ok(resp)
}

async fn logout_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(tok) = extract_session_token(&headers) {
        if let Some(sess) = verify_session_token(&st.db, Some(&tok)) {
            let sid = sess_sid(&sess);
            if !sid.is_empty() {
                st.db.revoke_session(sid);
            }
        }
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, clear_session_cookie_header(&headers));
    resp
}

async fn auth_me_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    let is_root = user_is_root(&st.db, user);
    let role = if is_root { ROLE_ROOT } else { ROLE_USER };
    let display_name = st
        .db
        .get_user_public(user)
        .and_then(|u| u["display_name"].as_str().map(String::from))
        .unwrap_or_default();
    Ok(Json(json!({
        "authenticated": true,
        "username": user,
        "display_name": display_name,
        "role": role,
        "is_root": is_root,
        "registration_enabled": is_registration_enabled(&st.db),
        "session_id": sess_sid(&sess),
        "totp_enabled": is_user_totp_enabled(&st.db, user),
        "gemini_configured": !get_gemini_api_key(&st.db).is_empty(),
        "passkey_count": st.db.list_passkeys(user).len(),
    })))
}

async fn admin_list_users_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let _root = require_root(&st.db, &sess)?;
    Ok(Json(json!({
        "users": st.db.list_users(),
        "registration_enabled": is_registration_enabled(&st.db),
    })))
}

#[derive(Deserialize)]
struct AdminCreateUserReq {
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    role: String,
}

async fn admin_create_user_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Json(body): Json<AdminCreateUserReq>,
) -> Result<Response, ApiErr> {
    let _root = require_root(&st.db, &sess)?;
    let uname = normalize_username(&body.username)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    let role =
        normalize_role(&body.role).map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    let pw_len = body.password.chars().count();
    if !(8..=1024).contains(&pw_len) {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Password must be between 8 and 1024 characters",
        ));
    }
    let pw = body.password.clone();
    let pw_hash = tokio::task::spawn_blocking(move || hash_password(&pw))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let user = st
        .db
        .create_user(&uname, &body.display_name, &pw_hash, role)
        .map_err(|e| {
            let msg = e.to_string();
            let status = if msg.contains("already exists") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            api_err(status, msg)
        })?;
    Ok((StatusCode::CREATED, Json(json!({"ok": true, "user": user}))).into_response())
}

#[derive(Deserialize)]
struct AdminUpdateUserReq {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    disabled: Option<bool>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    reset_totp: bool,
}

async fn admin_update_user_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(target): AxumPath<String>,
    Json(body): Json<AdminUpdateUserReq>,
) -> Result<Json<Value>, ApiErr> {
    let actor = require_root(&st.db, &sess)?;
    let target_norm = target.trim().to_ascii_lowercase();
    if actor.eq_ignore_ascii_case(&target_norm) {
        if body.disabled == Some(true) {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "You cannot disable your own account",
            ));
        }
        if let Some(ref r) = body.role {
            if !r.trim().eq_ignore_ascii_case(ROLE_ROOT) {
                return Err(api_err(
                    StatusCode::BAD_REQUEST,
                    "You cannot remove your own root role",
                ));
            }
        }
    }
    let pw_hash = if let Some(ref pw) = body.password {
        if pw.is_empty() {
            None
        } else {
            let pw_len = pw.chars().count();
            if !(8..=1024).contains(&pw_len) {
                return Err(api_err(
                    StatusCode::BAD_REQUEST,
                    "Password must be between 8 and 1024 characters",
                ));
            }
            let pw_c = pw.clone();
            Some(
                tokio::task::spawn_blocking(move || hash_password(&pw_c))
                    .await
                    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
            )
        }
    } else {
        None
    };
    let user = st
        .db
        .update_user_admin(
            &target_norm,
            body.display_name.as_deref(),
            body.role.as_deref(),
            body.disabled,
            pw_hash.as_deref(),
            body.reset_totp,
        )
        .map_err(|e| {
            let msg = e.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            api_err(status, msg)
        })?;
    // Keep legacy password/totp settings synced if root user was edited.
    if target_norm == get_default_username().to_ascii_lowercase() {
        if let Some(ref h) = pw_hash {
            let _ = st.db.set_setting("password_hash", &json!(h));
        }
        if body.reset_totp {
            let _ = st.db.set_setting("totp_enabled", &json!(false));
            let _ = st.db.delete_setting("totp_secret");
        }
    }
    Ok(Json(json!({"ok": true, "user": user})))
}

async fn admin_delete_user_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(target): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let actor = require_root(&st.db, &sess)?;
    let target_norm = target.trim().to_ascii_lowercase();
    if actor.eq_ignore_ascii_case(&target_norm) {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "You cannot delete your own account",
        ));
    }
    let deleted = st.db.delete_user(&target_norm).map_err(|e| {
        let msg = e.to_string();
        let status = if msg.contains("not found") {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_REQUEST
        };
        api_err(status, msg)
    })?;
    if !deleted {
        return Err(api_err(StatusCode::NOT_FOUND, "User not found"));
    }
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct RegistrationToggleReq {
    enabled: bool,
}

async fn admin_set_registration_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Json(body): Json<RegistrationToggleReq>,
) -> Result<Json<Value>, ApiErr> {
    let _root = require_root(&st.db, &sess)?;
    st.db
        .set_setting("allow_user_registration", &json!(body.enabled))
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "registration_enabled": body.enabled,
    })))
}

async fn admin_db_status_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let _root = require_root(&st.db, &sess)?;
    Ok(Json(st.db.db_status()))
}

async fn list_sessions_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    let cur = sess_sid(&sess);
    let items: Vec<Value> = st
        .db
        .list_sessions(user)
        .into_iter()
        .map(|mut s| {
            let is_cur = s["id"].as_str() == Some(cur);
            if let Some(o) = s.as_object_mut() {
                o.insert("current".to_string(), json!(is_cur));
                o.insert("is_current".to_string(), json!(is_cur));
            }
            s
        })
        .collect();
    Ok(Json(json!({"sessions": items})))
}

async fn revoke_session_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    if !st.db.revoke_session_for_user(&sid, user) {
        return Err(api_err(StatusCode::NOT_FOUND, "Session not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn revoke_other_sessions_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    let cur = sess_sid(&sess);
    let revoked = st.db.revoke_other_sessions(user, cur);
    Ok(Json(json!({"ok": true, "revoked": revoked})))
}

#[derive(Deserialize)]
struct ChangePwReq {
    current_password: String,
    new_password: String,
}

async fn change_password_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<ChangePwReq>,
) -> Result<Json<Value>, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed attempts. Try again in {wait}s."),
        ));
    }
    let user = sess_user(&sess)?.to_string();
    let cur_pw = body.current_password.clone();
    let db_chk = st.db.clone();
    let pw_ok = tokio::task::spawn_blocking(move || verify_password(&db_chk, &user, &cur_pw))
        .await
        .unwrap_or(false);
    if !pw_ok {
        record_login_failure(&ip);
        return Err(api_err(
            StatusCode::UNAUTHORIZED,
            "Current password incorrect",
        ));
    }
    if body.new_password.chars().count() < 8 || body.new_password.chars().count() > 1024 {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "New password must be between 8 and 1024 characters",
        ));
    }
    clear_login_failures(&ip);
    let new_pw = body.new_password.clone();
    let user_set = sess_user(&sess)?.to_string();
    let db_set = st.db.clone();
    tokio::task::spawn_blocking(move || set_user_password(&db_set, &user_set, &new_pw))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    let user = sess_user(&sess)?;
    let cur = sess_sid(&sess);
    st.db.revoke_other_sessions(user, cur);
    Ok(Json(json!({"ok": true})))
}

async fn totp_status_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    Ok(Json(json!({"enabled": is_user_totp_enabled(&st.db, user)})))
}

async fn totp_setup_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    if is_user_totp_enabled(&st.db, user) {
        return Err(api_err(
            StatusCode::CONFLICT,
            "2FA is already enabled; disable it first.",
        ));
    }
    let secret = generate_totp_secret();
    let _ = st.db.set_user_totp_pending(user, &secret);
    if user.eq_ignore_ascii_case(&get_default_username()) {
        let _ = st.db.set_setting("totp_pending_secret", &json!(secret));
    }
    let uri = build_totp_uri(user, &secret);
    let qr_svg = render_qr_svg(&uri);
    Ok(Json(
        json!({"secret": secret, "uri": uri, "qr_svg": qr_svg}),
    ))
}

#[derive(Deserialize)]
struct TotpCodeReq {
    code: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
}

async fn totp_enable_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<TotpCodeReq>,
) -> Result<Json<Value>, ApiErr> {
    let user_for_check = sess_user(&sess)?.to_string();
    if is_user_totp_enabled(&st.db, &user_for_check) {
        return Err(api_err(
            StatusCode::CONFLICT,
            "2FA is already enabled; disable it first.",
        ));
    }
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed 2FA attempts. Try again in {wait}s."),
        ));
    }
    let user = sess_user(&sess)?.to_string();
    let pw = if !body.current_password.is_empty() {
        body.current_password.clone()
    } else {
        body.password.clone()
    };
    let db_chk = st.db.clone();
    let user_chk = user.clone();
    let pw_ok = tokio::task::spawn_blocking(move || verify_password(&db_chk, &user_chk, &pw))
        .await
        .unwrap_or(false);
    if !pw_ok {
        record_login_failure(&ip);
        return Err(api_err(
            StatusCode::UNAUTHORIZED,
            "Current password required to enable 2FA",
        ));
    }
    let pending = get_user_totp_pending(&st.db, &user);
    if pending.is_empty() {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Run /api/auth/totp/setup first",
        ));
    }
    if !verify_totp_code_for_db(&st.db, &pending, &body.code, 1, true) {
        record_login_failure(&ip);
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Invalid verification code",
        ));
    }
    clear_login_failures(&ip);
    let _ = st.db.set_user_totp_enabled(&user, true, &pending);
    let _ = st.db.set_user_totp_pending(&user, "");
    if user.eq_ignore_ascii_case(&get_default_username()) {
        let _ = st.db.set_setting("totp_secret", &json!(pending));
        let _ = st.db.set_setting("totp_enabled", &json!(true));
        let _ = st.db.delete_setting("totp_pending_secret");
    }
    Ok(Json(
        json!({"ok": true, "enabled": true, "totp_enabled": true}),
    ))
}

#[derive(Deserialize)]
struct TotpDisableReq {
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    code: String,
}

async fn totp_disable_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<TotpDisableReq>,
) -> Result<Json<Value>, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed attempts. Try again in {wait}s."),
        ));
    }
    let user = sess_user(&sess)?.to_string();
    let user_chk = user.clone();
    let pw = if !body.current_password.is_empty() {
        body.current_password.clone()
    } else {
        body.password.clone()
    };
    let db_chk = st.db.clone();
    let pw_ok = tokio::task::spawn_blocking(move || verify_password(&db_chk, &user_chk, &pw))
        .await
        .unwrap_or(false);
    if !pw_ok {
        record_login_failure(&ip);
        return Err(api_err(StatusCode::UNAUTHORIZED, "Invalid password"));
    }
    if is_user_totp_enabled(&st.db, &user) {
        // v5.5.0 security fix: disabling 2FA requires a valid TOTP code — a
        // stolen session cookie + password alone can no longer strip the
        // second factor (an empty `code` used to silently disable it).
        if body.code.trim().is_empty() {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "2FA code required to disable 2FA",
            ));
        }
        let sec = get_user_totp_secret(&st.db, &user);
        if !verify_totp_code_for_db(&st.db, &sec, &body.code, 1, true) {
            record_login_failure(&ip);
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid 2FA code"));
        }
    }
    clear_login_failures(&ip);
    let _ = st.db.set_user_totp_enabled(&user, false, "");
    if user.eq_ignore_ascii_case(&get_default_username()) {
        let _ = st.db.set_setting("totp_enabled", &json!(false));
        let _ = st.db.delete_setting("totp_secret");
    }
    // v5.5.0 security fix: revoke every OTHER session so a hijacked cookie
    // cannot survive the 2FA teardown.
    let cur = sess_sid(&sess);
    st.db.revoke_other_sessions(&user, cur);
    Ok(Json(
        json!({"ok": true, "enabled": false, "totp_enabled": false}),
    ))
}

async fn list_passkeys_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    Ok(Json(json!({"passkeys": st.db.list_passkeys(user)})))
}

async fn passkey_reg_begin_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed attempts. Try again in {wait}s."),
        ));
    }
    let user = sess_user(&sess)?.to_string();
    let pw = body
        .as_ref()
        .and_then(|b| {
            b["current_password"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| b["password"].as_str())
        })
        .unwrap_or("")
        .to_string();
    let user_chk = user.clone();
    let db_chk = st.db.clone();
    let pw_ok = tokio::task::spawn_blocking(move || verify_password(&db_chk, &user_chk, &pw))
        .await
        .unwrap_or(false);
    if !pw_ok {
        record_login_failure(&ip);
        return Err(api_err(
            StatusCode::UNAUTHORIZED,
            "Current password required to register a passkey",
        ));
    }
    clear_login_failures(&ip);
    Ok(Json(begin_passkey_registration(&st.db, &user, &headers)))
}

async fn passkey_reg_complete_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    let name = body["name"].as_str().unwrap_or("Passkey");
    let cred = body.get("credential").unwrap_or(&body);
    let res = complete_passkey_registration(&st.db, user, name, cred, &headers)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(res))
}

async fn delete_passkey_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cred_id): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    if !st.db.delete_passkey_for_user(&cred_id, user) {
        return Err(api_err(StatusCode::NOT_FOUND, "Passkey not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn passkey_login_begin_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many login attempts. Try again in {wait}s."),
        ));
    }
    if let Err(wait) = check_passkey_begin_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many passkey login attempts. Try again in {wait}s."),
        ));
    }
    let user = body
        .as_ref()
        .and_then(|b| b["username"].as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| get_default_username().to_ascii_lowercase());
    let res = begin_passkey_login(&st.db, &user, &headers)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(res))
}

async fn passkey_login_complete_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed login attempts. Try again in {wait}s."),
        ));
    }
    let user = body["username"]
        .as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| get_default_username().to_ascii_lowercase());
    let challenge_id = body["challenge_id"].as_str().unwrap_or(&user);
    let cred = body.get("credential").unwrap_or(&body);
    let user = match complete_passkey_login(&st.db, &user, challenge_id, cred, &headers) {
        Ok(u) => u,
        Err(e) => {
            record_login_failure(&ip);
            return Err(api_err(StatusCode::UNAUTHORIZED, e.to_string()));
        }
    };
    clear_login_failures(&ip);
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (token, _) = create_session_token(&st.db, &user, &ip, ua)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    st.db.update_user_last_login(&user);
    let is_root = user_is_root(&st.db, &user);
    let role = if is_root { ROLE_ROOT } else { ROLE_USER };
    let mut resp = Json(json!({
        "ok": true,
        "username": user,
        "role": role,
        "is_root": is_root,
    }))
    .into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        set_session_cookie_header(&token, &headers),
    );
    Ok(resp)
}
