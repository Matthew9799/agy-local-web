//! Authentication, sessions, password management, TOTP 2FA, and WebAuthn passkey routes.

use std::net::SocketAddr;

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
    create_session_token, extract_cookie, generate_totp_secret, get_client_ip,
    get_default_username, get_totp_secret, is_totp_enabled, record_login_failure, render_qr_svg,
    set_new_password, verify_password, verify_session_token, verify_totp_code, SESSION_COOKIE_NAME,
    SESSION_TTL_SECONDS,
};
use crate::util::env_truthy;
use crate::AppState;

use super::common::{api_err, sess_sid, sess_user, ApiErr, AuthSession};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/login", post(login_handler))
        .route("/api/auth/logout", post(logout_handler))
        .route("/api/auth/me", get(auth_me_handler))
        .route("/api/auth/sessions", get(list_sessions_handler))
        .route("/api/auth/sessions/:sid", delete(revoke_session_handler))
        .route("/api/auth/sessions/revoke-others", post(revoke_other_sessions_handler))
        .route("/api/auth/change-password", post(change_password_handler))
        .route("/api/auth/totp/status", get(totp_status_handler))
        .route("/api/auth/totp/setup", post(totp_setup_handler))
        .route("/api/auth/totp/enable", post(totp_enable_handler))
        .route("/api/auth/totp/disable", post(totp_disable_handler))
        .route("/api/auth/passkeys", get(list_passkeys_handler))
        .route("/api/auth/passkeys/register/begin", post(passkey_reg_begin_handler))
        .route("/api/auth/passkeys/register/complete", post(passkey_reg_complete_handler))
        .route("/api/auth/passkeys/:cred_id", delete(delete_passkey_handler))
        .route("/api/auth/passkeys/login/begin", post(passkey_login_begin_handler))
        .route("/api/auth/passkeys/login/complete", post(passkey_login_complete_handler))
        // Exact v4.2.7 /api/security/* and /api/auth/passkey/* route aliases
        .route("/api/security/sessions", get(list_sessions_handler))
        .route("/api/security/sessions/:sid", delete(revoke_session_handler))
        .route("/api/security/sessions/revoke-others", post(revoke_other_sessions_handler))
        .route("/api/security/password", post(change_password_handler))
        .route("/api/security/totp/status", get(totp_status_handler))
        .route("/api/security/totp/setup", post(totp_setup_handler))
        .route("/api/security/totp/enable", post(totp_enable_handler))
        .route("/api/security/totp/disable", post(totp_disable_handler))
        .route("/api/security/passkeys", get(list_passkeys_handler))
        .route("/api/security/passkeys/:cred_id", delete(delete_passkey_handler))
        .route("/api/auth/passkey/login/options", post(passkey_login_begin_handler))
        .route("/api/auth/passkey/login/verify", post(passkey_login_complete_handler))
        .route("/api/auth/passkey/register/options", post(passkey_reg_begin_handler))
        .route("/api/auth/passkey/register/verify", post(passkey_reg_complete_handler))
}

fn set_session_cookie_header(token: &str) -> HeaderValue {
    let secure = if env_truthy("AGY_FORCE_SECURE_COOKIE") { "; Secure" } else { "" };
    let val = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECONDS}{secure}"
    );
    HeaderValue::from_str(&val).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn clear_session_cookie_header() -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
    ))
    .unwrap()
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
    if !verify_password(&st.db, &body.username, &body.password) {
        record_login_failure(&ip);
        return Err(api_err(StatusCode::UNAUTHORIZED, "Invalid username or password"));
    }
    if is_totp_enabled(&st.db) {
        let code = body.totp_code.as_deref().unwrap_or("").trim();
        if code.is_empty() {
            return Ok((
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Authenticator 2FA code required", "totp_required": true})),
            )
                .into_response());
        }
        let secret = get_totp_secret(&st.db);
        if !verify_totp_code(&secret, code, 1, true) {
            record_login_failure(&ip);
            return Ok((
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Invalid 2FA code", "totp_required": true})),
            )
                .into_response());
        }
    }
    clear_login_failures(&ip);
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    let (token, _sid) = create_session_token(&st.db, &body.username, &ip, ua)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut resp = Json(json!({
        "ok": true,
        "username": body.username,
        "totp_enabled": is_totp_enabled(&st.db),
    }))
    .into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, set_session_cookie_header(&token));
    Ok(resp)
}

async fn logout_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(tok) = extract_cookie(&headers, SESSION_COOKIE_NAME) {
        if let Some(sess) = verify_session_token(&st.db, Some(&tok)) {
            let sid = sess_sid(&sess);
            if !sid.is_empty() {
                st.db.revoke_session(sid);
            }
        }
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, clear_session_cookie_header());
    resp
}

async fn auth_me_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
    Ok(Json(json!({
        "authenticated": true,
        "username": user,
        "session_id": sess_sid(&sess),
        "totp_enabled": is_totp_enabled(&st.db),
        "gemini_configured": !get_gemini_api_key(&st.db).is_empty(),
        "passkey_count": st.db.list_passkeys(user).len(),
    })))
}

async fn list_sessions_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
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
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.revoke_session(&sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Session not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn revoke_other_sessions_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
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
    Json(body): Json<ChangePwReq>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
    if !verify_password(&st.db, user, &body.current_password) {
        return Err(api_err(StatusCode::UNAUTHORIZED, "Current password incorrect"));
    }
    if body.new_password.len() < 8 {
        return Err(api_err(StatusCode::BAD_REQUEST, "New password must be at least 8 characters"));
    }
    set_new_password(&st.db, &body.new_password)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let cur = sess_sid(&sess);
    st.db.revoke_other_sessions(user, cur);
    Ok(Json(json!({"ok": true})))
}

async fn totp_status_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({"enabled": is_totp_enabled(&st.db)})))
}

async fn totp_setup_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
    let secret = generate_totp_secret();
    let _ = st.db.set_setting("totp_pending_secret", &json!(secret));
    let uri = build_totp_uri(user, &secret);
    let qr_svg = render_qr_svg(&uri);
    Ok(Json(json!({"secret": secret, "uri": uri, "qr_svg": qr_svg})))
}

#[derive(Deserialize)]
struct TotpCodeReq {
    code: String,
}

async fn totp_enable_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<TotpCodeReq>,
) -> Result<Json<Value>, ApiErr> {
    let pending = st
        .db
        .get_setting("totp_pending_secret")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    if pending.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Run /api/auth/totp/setup first"));
    }
    if !verify_totp_code(&pending, &body.code, 1, true) {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid verification code"));
    }
    let _ = st.db.set_setting("totp_secret", &json!(pending));
    let _ = st.db.set_setting("totp_enabled", &json!(true));
    let _ = st.db.delete_setting("totp_pending_secret");
    Ok(Json(json!({"ok": true, "enabled": true, "totp_enabled": true})))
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
    Json(body): Json<TotpDisableReq>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
    let pw = if !body.current_password.is_empty() {
        &body.current_password
    } else {
        &body.password
    };
    if !verify_password(&st.db, user, pw) {
        return Err(api_err(StatusCode::UNAUTHORIZED, "Invalid password"));
    }
    if is_totp_enabled(&st.db) && !body.code.trim().is_empty() {
        let sec = get_totp_secret(&st.db);
        if !verify_totp_code(&sec, &body.code, 1, true) {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid 2FA code"));
        }
    }
    let _ = st.db.set_setting("totp_enabled", &json!(false));
    let _ = st.db.delete_setting("totp_secret");
    Ok(Json(json!({"ok": true, "enabled": false, "totp_enabled": false})))
}

async fn list_passkeys_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
    Ok(Json(json!({"passkeys": st.db.list_passkeys(user)})))
}

async fn passkey_reg_begin_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
    Ok(Json(begin_passkey_registration(&st.db, user, &headers)))
}

async fn passkey_reg_complete_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess);
    let name = body["name"].as_str().unwrap_or("Passkey");
    let cred = body.get("credential").unwrap_or(&body);
    let res = complete_passkey_registration(&st.db, user, name, cred, &headers)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(res))
}

async fn delete_passkey_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(cred_id): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.delete_passkey(&cred_id) {
        return Err(api_err(StatusCode::NOT_FOUND, "Passkey not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn passkey_login_begin_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let user = body
        .as_ref()
        .and_then(|b| b["username"].as_str())
        .map(str::to_string)
        .unwrap_or_else(get_default_username);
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
        .map(str::to_string)
        .unwrap_or_else(get_default_username);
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
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    let (token, _) = create_session_token(&st.db, &user, &ip, ua)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut resp = Json(json!({"ok": true, "username": user})).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, set_session_cookie_header(&token));
    Ok(resp)
}
