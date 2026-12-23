//! Admin user management: list/create/update/delete, registration toggle, db-status. Split 1:1 from `auth.rs` (v5.22.0).

use axum::extract::{Path as AxumPath, State};

use axum::http::StatusCode;

use axum::response::{IntoResponse, Response};

use axum::Json;

use serde::Deserialize;

use serde_json::{json, Value};

use crate::auth::{get_default_username, hash_password, is_registration_enabled};

use crate::db::{normalize_role, normalize_username, ROLE_ROOT};

use crate::AppState;

use super::super::common::{api_err, require_root, ApiErr, AuthSession};

pub(super) async fn admin_list_users_handler(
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
pub(super) struct AdminCreateUserReq {
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    role: String,
}

pub(super) async fn admin_create_user_handler(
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
pub(super) struct AdminUpdateUserReq {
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

pub(super) async fn admin_update_user_handler(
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

pub(super) async fn admin_delete_user_handler(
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
pub(super) struct RegistrationToggleReq {
    enabled: bool,
}

pub(super) async fn admin_set_registration_handler(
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

pub(super) async fn admin_db_status_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let _root = require_root(&st.db, &sess)?;
    Ok(Json(st.db.db_status()))
}
