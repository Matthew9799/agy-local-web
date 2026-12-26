//! Session / password auth: config, register, login, logout, me, sessions, change-password. Split 1:1 from `auth.rs` (v5.22.0).

use axum::extract::{ConnectInfo, Path as AxumPath, State};
use std::net::SocketAddr;

use axum::http::{header, HeaderMap, StatusCode};

use axum::response::{IntoResponse, Response};

use axum::Json;

use serde::Deserialize;

use serde_json::{json, Value};

use crate::agent::get_gemini_api_key;

use crate::auth::{
    check_login_rate_limit, check_totp_prompt_rate_limit, clear_login_failures,
    clear_totp_prompt_attempts, create_session_token, extract_session_token, get_client_ip,
    get_user_totp_secret, hash_password, is_registration_enabled, is_user_totp_enabled,
    record_login_failure, record_totp_prompt_attempt, set_user_password, verify_password,
    verify_session_token, verify_totp_code_for_db,
};

use crate::db::{normalize_username, ROLE_ROOT, ROLE_USER};

use crate::AppState;

use super::super::common::{api_err, sess_sid, sess_user, ApiErr, AuthSession};

use super::common::{
    check_register_rate_limit, clear_session_cookie_header, set_session_cookie_header, user_is_root,
};

pub(super) async fn auth_config_handler(State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "registration_enabled": is_registration_enabled(&st.db),
    }))
}

#[derive(Deserialize)]
pub(super) struct RegisterReq {
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
}

pub(super) async fn register_handler(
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
pub(super) struct LoginReq {
    username: String,
    password: String,
    #[serde(default)]
    totp_code: Option<String>,
}

pub(super) async fn login_handler(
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
    if body.totp_code.as_deref().unwrap_or("").trim().is_empty() {
        if let Err(wait) = check_totp_prompt_rate_limit(&ip, &uname) {
            return Err(api_err(
                StatusCode::TOO_MANY_REQUESTS,
                format!("Too many login attempts. Try again in {wait}s."),
            ));
        }
    }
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
            record_totp_prompt_attempt(&ip, &uname);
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
    clear_totp_prompt_attempts(&ip, &uname);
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

pub(super) async fn logout_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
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

pub(super) async fn auth_me_handler(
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

pub(super) async fn list_sessions_handler(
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

pub(super) async fn revoke_session_handler(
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

pub(super) async fn revoke_other_sessions_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    let cur = sess_sid(&sess);
    let revoked = st.db.revoke_other_sessions(user, cur);
    Ok(Json(json!({"ok": true, "revoked": revoked})))
}

#[derive(Deserialize)]
pub(super) struct ChangePwReq {
    current_password: String,
    new_password: String,
}

pub(super) async fn change_password_handler(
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
