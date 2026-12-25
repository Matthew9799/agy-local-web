//! Shared Axum extractors, error helpers, SSE response formatting, and header utilities.

pub mod confine;

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response, Sse};
use axum::Json;
use futures_util::Stream;
use serde_json::{json, Value};

use crate::auth::require_session;
use crate::AppState;

pub(super) type ApiErr = (StatusCode, Json<Value>);

pub(super) fn api_err(status: StatusCode, detail: impl Into<String>) -> ApiErr {
    (status, Json(json!({ "detail": detail.into() })))
}

/// Axum extractor enforcing authenticated session cookie / bearer token on protected handlers.
pub(super) struct AuthSession(pub Value);

#[axum::async_trait]
impl FromRequestParts<AppState> for AuthSession {
    type Rejection = ApiErr;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        require_session(&state.db, &parts.headers)
            .map(AuthSession)
            .map_err(|_| api_err(StatusCode::UNAUTHORIZED, "Authentication required"))
    }
}

/// Axum extractor enforcing authenticated session AND root role.
pub(super) struct RequireRoot(pub Value);

#[axum::async_trait]
impl FromRequestParts<AppState> for RequireRoot {
    type Rejection = ApiErr;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let AuthSession(sess) = AuthSession::from_request_parts(parts, state).await?;
        let _ = require_root(&state.db, &sess)?;
        Ok(RequireRoot(sess))
    }
}

/// Like `Option<Json<T>>`, but NEVER swallows malformed or wrong-typed JSON.
/// Empty/whitespace-only bodies yield `None`; any non-empty body that fails
/// deserialization into `T` fails loudly with HTTP `422`.
pub(super) struct OptionalJson<T>(pub Option<T>);

#[axum::async_trait]
impl<S, T> FromRequest<S> for OptionalJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = ApiErr;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| api_err(e.status(), e.body_text()))?;
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(OptionalJson(None));
        }
        serde_json::from_slice::<T>(&bytes)
            .map(|v| OptionalJson(Some(v)))
            .map_err(|e| {
                api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("Invalid request body: {e}"),
                )
            })
    }
}

pub(super) fn auth_is_root(db: &crate::db::Database, sess: &Value) -> (String, bool) {
    let user = sess_user(sess).unwrap_or("").trim().to_ascii_lowercase();
    let is_root = !user.is_empty() && db.is_user_root(&user);
    (user, is_root)
}

pub(super) fn require_root(db: &crate::db::Database, sess: &Value) -> Result<String, ApiErr> {
    let user = sess_user(sess)?.to_string();
    let norm = user.trim().to_ascii_lowercase();
    if norm.is_empty() || !db.is_user_root(&norm) {
        return Err(api_err(StatusCode::FORBIDDEN, "Root privileges required"));
    }
    Ok(user)
}

pub(super) fn ensure_conv_access(
    db: &crate::db::Database,
    sess: &Value,
    cid: &str,
) -> Result<(String, bool), ApiErr> {
    let (user, is_root) = auth_is_root(db, sess);
    if !db.user_owns_conversation(cid, &user, is_root) {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    Ok((user, is_root))
}

/// Review fix v5.5.9 P2-2: auth identity is NEVER defaulted. `verify_session_token`
/// already requires the `u` claim, so a missing claim means the session payload
/// is malformed — fail closed with 401 instead of manufacturing an `admin` identity.
pub(super) fn sess_user(sess: &Value) -> Result<&str, ApiErr> {
    sess["u"]
        .as_str()
        .or_else(|| sess["username"].as_str())
        .ok_or_else(|| {
            api_err(
                StatusCode::UNAUTHORIZED,
                "Session is missing a user identity",
            )
        })
}

pub(super) fn sess_sid(sess: &Value) -> &str {
    sess["sid"]
        .as_str()
        .or_else(|| sess["session_id"].as_str())
        .unwrap_or("")
}

pub(super) fn origin_host_from_headers(headers: &HeaderMap) -> String {
    crate::auth::get_rp_info(headers).0
}

pub(super) fn sse_response<S>(stream: S) -> Response
where
    S: Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>> + Send + 'static,
{
    let mut resp = Sse::new(stream).into_response();
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    resp
}
