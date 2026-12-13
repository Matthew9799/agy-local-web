//! Shared Axum extractors, error helpers, SSE response formatting, and header utilities.

use std::collections::BTreeMap;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response, Sse};
use axum::Json;
use futures_util::Stream;
use serde_json::{json, Value};

use crate::auth::require_session;
use crate::util::json_string_map;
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

pub(super) fn sess_user(sess: &Value) -> &str {
    sess["u"].as_str().or_else(|| sess["username"].as_str()).unwrap_or("admin")
}

pub(super) fn sess_sid(sess: &Value) -> &str {
    sess["sid"].as_str().or_else(|| sess["session_id"].as_str()).unwrap_or("")
}

pub(super) fn json_extra_headers(v: &Value) -> BTreeMap<String, String> {
    json_string_map(v)
}

pub(super) fn origin_host_from_headers(headers: &HeaderMap) -> String {
    headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .split(':')
        .next()
        .unwrap_or("localhost")
        .to_string()
}

pub(super) fn sse_response<S>(stream: S) -> Response
where
    S: Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>> + Send + 'static,
{
    let mut resp = Sse::new(stream).into_response();
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
    resp
}
