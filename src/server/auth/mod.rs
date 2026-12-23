//! Authentication, sessions, password management, TOTP 2FA, and WebAuthn passkey routes.
//! Split 1:1 into `common` (helpers), `session`, `admin`, `totp`, and `passkeys` (v5.22.0).

pub mod admin;
pub mod common;
pub mod passkeys;
pub mod session;
pub mod totp;

use crate::AppState;
use axum::routing::{delete, get, post};
use axum::Router;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/config", get(session::auth_config_handler))
        .route("/api/auth/register", post(session::register_handler))
        .route("/api/auth/login", post(session::login_handler))
        .route("/api/auth/logout", post(session::logout_handler))
        .route("/api/auth/me", get(session::auth_me_handler))
        .route(
            "/api/admin/users",
            get(admin::admin_list_users_handler).post(admin::admin_create_user_handler),
        )
        .route(
            "/api/admin/users/:username",
            axum::routing::patch(admin::admin_update_user_handler)
                .delete(admin::admin_delete_user_handler),
        )
        .route(
            "/api/admin/registration",
            axum::routing::put(admin::admin_set_registration_handler),
        )
        .route("/api/admin/db-status", get(admin::admin_db_status_handler))
        .route("/api/auth/sessions", get(session::list_sessions_handler))
        .route(
            "/api/auth/sessions/:sid",
            delete(session::revoke_session_handler),
        )
        .route(
            "/api/auth/sessions/revoke-others",
            post(session::revoke_other_sessions_handler),
        )
        .route(
            "/api/auth/change-password",
            post(session::change_password_handler),
        )
        .route("/api/auth/totp/status", get(totp::totp_status_handler))
        .route("/api/auth/totp/setup", post(totp::totp_setup_handler))
        .route("/api/auth/totp/enable", post(totp::totp_enable_handler))
        .route("/api/auth/totp/disable", post(totp::totp_disable_handler))
        .route("/api/auth/passkeys", get(passkeys::list_passkeys_handler))
        .route(
            "/api/auth/passkeys/register/begin",
            post(passkeys::passkey_reg_begin_handler),
        )
        .route(
            "/api/auth/passkeys/register/complete",
            post(passkeys::passkey_reg_complete_handler),
        )
        .route(
            "/api/auth/passkeys/:cred_id",
            delete(passkeys::delete_passkey_handler),
        )
        .route(
            "/api/auth/passkeys/login/begin",
            post(passkeys::passkey_login_begin_handler),
        )
        .route(
            "/api/auth/passkeys/login/complete",
            post(passkeys::passkey_login_complete_handler),
        )
        // Exact v4.2.7 /api/security/* and /api/auth/passkey/* route aliases.
        // DEPRECATION NOTE (review fix v5.5.9 P3-5): these are compatibility
        // shims only — the canonical surface is /api/auth/* (and
        // /api/auth/passkeys/*). They are kept for old bookmarks/scripts and
        // should be removed in a future major release; do not add new callers.
        .route(
            "/api/security/sessions",
            get(session::list_sessions_handler),
        )
        .route(
            "/api/security/sessions/:sid",
            delete(session::revoke_session_handler),
        )
        .route(
            "/api/security/sessions/revoke-others",
            post(session::revoke_other_sessions_handler),
        )
        .route(
            "/api/security/password",
            post(session::change_password_handler),
        )
        .route("/api/security/totp/status", get(totp::totp_status_handler))
        .route("/api/security/totp/setup", post(totp::totp_setup_handler))
        .route("/api/security/totp/enable", post(totp::totp_enable_handler))
        .route(
            "/api/security/totp/disable",
            post(totp::totp_disable_handler),
        )
        .route(
            "/api/security/passkeys",
            get(passkeys::list_passkeys_handler),
        )
        .route(
            "/api/security/passkeys/:cred_id",
            delete(passkeys::delete_passkey_handler),
        )
        .route(
            "/api/auth/passkey/login/options",
            post(passkeys::passkey_login_begin_handler),
        )
        .route(
            "/api/auth/passkey/login/verify",
            post(passkeys::passkey_login_complete_handler),
        )
        .route(
            "/api/auth/passkey/register/options",
            post(passkeys::passkey_reg_begin_handler),
        )
        .route(
            "/api/auth/passkey/register/verify",
            post(passkeys::passkey_reg_complete_handler),
        )
}
