//! WebAuthn passkeys: list, register begin/complete, delete, login begin/complete. Split 1:1 from `auth.rs` (v5.22.0).

use axum::extract::{ConnectInfo, Path as AxumPath, State};
use std::net::SocketAddr;

use axum::http::{header, HeaderMap, StatusCode};

use axum::response::{IntoResponse, Response};

use axum::Json;

use serde_json::{json, Value};

use crate::auth::{
    begin_passkey_login, begin_passkey_registration, check_login_rate_limit, clear_login_failures,
    complete_passkey_login, complete_passkey_registration, create_session_token, get_client_ip,
    get_default_username, get_user_totp_secret, is_user_totp_enabled, record_login_failure,
    verify_password, verify_totp_code_for_db,
};

use crate::db::{ROLE_ROOT, ROLE_USER};

use crate::AppState;

use super::super::common::{api_err, sess_user, ApiErr, AuthSession};

use super::common::{check_passkey_begin_rate_limit, set_session_cookie_header, user_is_root};

pub(super) async fn list_passkeys_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    Ok(Json(json!({"passkeys": st.db.list_passkeys(user)})))
}

pub(super) async fn passkey_reg_begin_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    super::super::common::OptionalJson(body): super::super::common::OptionalJson<
        crate::contracts::PasskeyRegBeginReq,
    >,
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
            b.current_password
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(b.password.as_deref())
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
    if is_user_totp_enabled(&st.db, &user) {
        let code = body
            .as_ref()
            .and_then(|b| b.totp_code.as_deref())
            .unwrap_or("")
            .trim();
        if code.is_empty() {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "2FA code required to register a passkey",
            ));
        }
        let secret = get_user_totp_secret(&st.db, &user);
        if !verify_totp_code_for_db(&st.db, &secret, code, 1, true) {
            record_login_failure(&ip);
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid 2FA code"));
        }
    }
    Ok(Json(begin_passkey_registration(&st.db, &user, &headers)))
}

pub(super) async fn passkey_reg_complete_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<crate::contracts::PasskeyRegCompleteReq>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    let name = body.name.as_deref().unwrap_or("Passkey");
    let raw_body = serde_json::to_value(&body)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let cred = body.credential.as_ref().unwrap_or(&raw_body);
    let res = complete_passkey_registration(&st.db, user, name, cred, &headers)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(res))
}

pub(super) async fn delete_passkey_handler(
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

pub(super) async fn passkey_login_begin_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Option<Json<crate::contracts::PasskeyLoginBeginReq>>,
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
        .and_then(|b| b.username.as_deref())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| get_default_username().to_ascii_lowercase());
    let res = begin_passkey_login(&st.db, &user, &headers)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(res))
}

pub(super) async fn passkey_login_complete_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<crate::contracts::PasskeyLoginCompleteReq>,
) -> Result<Response, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed login attempts. Try again in {wait}s."),
        ));
    }
    let user = body
        .username
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| get_default_username().to_ascii_lowercase());
    let challenge_id = body.challenge_id.as_deref().unwrap_or(&user);
    let raw_body = serde_json::to_value(&body)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let cred = body.credential.as_ref().unwrap_or(&raw_body);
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
