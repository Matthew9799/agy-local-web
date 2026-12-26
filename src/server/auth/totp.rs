//! TOTP 2FA: status, setup, enable, disable. Split 1:1 from `auth.rs` (v5.22.0).

use axum::extract::{ConnectInfo, State};
use std::net::SocketAddr;

use axum::http::{HeaderMap, StatusCode};

use axum::Json;

use serde::Deserialize;

use serde_json::{json, Value};

use crate::auth::{
    build_totp_uri, check_login_rate_limit, generate_totp_secret, get_client_ip,
    get_default_username, get_user_totp_pending, get_user_totp_secret, is_user_totp_enabled,
    record_login_failure, render_qr_svg, verify_password, verify_totp_code_for_db,
};

use crate::AppState;

use super::super::common::{api_err, sess_sid, sess_user, ApiErr, AuthSession};

pub(super) async fn totp_status_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let user = sess_user(&sess)?;
    Ok(Json(json!({"enabled": is_user_totp_enabled(&st.db, user)})))
}

pub(super) async fn totp_setup_handler(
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
    st.db.set_user_totp_pending(user, &secret).map_err(|e| {
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to persist 2FA setup: {e}"),
        )
    })?;
    if user.eq_ignore_ascii_case(&get_default_username()) {
        st.db
            .set_setting("totp_pending_secret", &json!(secret))
            .map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to persist legacy 2FA setup: {e}"),
                )
            })?;
    }
    let uri = build_totp_uri(user, &secret);
    let qr_svg = render_qr_svg(&uri);
    Ok(Json(
        json!({"secret": secret, "uri": uri, "qr_svg": qr_svg}),
    ))
}

#[derive(Deserialize)]
pub(super) struct TotpCodeReq {
    code: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
}

pub(super) async fn totp_enable_handler(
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
    st.db
        .set_user_totp_enabled(&user, true, &pending)
        .map_err(|e| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to enable 2FA: {e}"),
            )
        })?;
    st.db.set_user_totp_pending(&user, "").map_err(|e| {
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to clear pending 2FA secret: {e}"),
        )
    })?;
    if user.eq_ignore_ascii_case(&get_default_username()) {
        st.db
            .set_setting("totp_secret", &json!(pending))
            .map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to persist legacy 2FA secret: {e}"),
                )
            })?;
        st.db
            .set_setting("totp_enabled", &json!(true))
            .map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to persist legacy 2FA state: {e}"),
                )
            })?;
        st.db.delete_setting("totp_pending_secret").map_err(|e| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to clear legacy pending 2FA secret: {e}"),
            )
        })?;
    }
    Ok(Json(
        json!({"ok": true, "enabled": true, "totp_enabled": true}),
    ))
}

#[derive(Deserialize)]
pub(super) struct TotpDisableReq {
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    code: String,
}

pub(super) async fn totp_disable_handler(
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
    st.db.set_user_totp_enabled(&user, false, "").map_err(|e| {
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to disable 2FA: {e}"),
        )
    })?;
    if user.eq_ignore_ascii_case(&get_default_username()) {
        st.db
            .set_setting("totp_enabled", &json!(false))
            .map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to persist legacy 2FA state: {e}"),
                )
            })?;
        st.db.delete_setting("totp_secret").map_err(|e| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to delete legacy 2FA secret: {e}"),
            )
        })?;
    }
    // v5.5.0 security fix: revoke every OTHER session so a hijacked cookie
    // cannot survive the 2FA teardown.
    let cur = sess_sid(&sess);
    st.db.revoke_other_sessions(&user, cur);
    Ok(Json(
        json!({"ok": true, "enabled": false, "totp_enabled": false}),
    ))
}
