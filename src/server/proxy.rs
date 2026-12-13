//! Internal LLM retry proxy and unified provider / Strata control routes.

use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::agent::get_gemini_api_key;
use crate::auth::constant_time_eq;
use crate::config::load_config_cached;
use crate::providers::{get_provider_upstream, get_unified_status, internal_proxy_token};
use crate::strata::{ensure_loaded, send_wol, unload_model};
use crate::AppState;

use super::common::{api_err, ApiErr, AuthSession};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/internal/llm/:token/v1/*path", any(internal_llm_proxy_handler))
        .route("/api/status", get(status_handler))
        .route("/api/strata/wake", post(strata_wake_handler))
        .route("/api/strata/load", post(strata_load_handler))
        .route("/api/strata/unload", post(strata_unload_handler))
}

async fn internal_llm_proxy_handler(
    State(st): State<AppState>,
    AxumPath((token, path)): AxumPath<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiErr> {
    if !constant_time_eq(token.as_bytes(), internal_proxy_token().as_bytes()) {
        return Err(api_err(StatusCode::FORBIDDEN, "Invalid proxy token"));
    }
    let cfg = load_config_cached(&st.db);
    let upstream = get_provider_upstream(&cfg);
    let base = upstream["base_url"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let target_url = format!("{base}/{}", path.trim_start_matches('/'));
    let ak = upstream["api_key"].as_str().unwrap_or("");

    let mut last_err = String::from("Upstream unavailable");
    for attempt in 0..3 {
        let mut req = st.http.request(method.clone(), &target_url).body(body.clone());
        if let Some(ct) = headers.get("content-type").and_then(|v| v.to_str().ok()) {
            req = req.header("content-type", ct);
        }
        if !ak.is_empty() && ak != "none" {
            req = req.bearer_auth(ak);
        }
        match req.send().await {
            Ok(resp) if resp.status().as_u16() != 503 || attempt == 2 => {
                let st_code = StatusCode::from_u16(resp.status().as_u16())
                    .unwrap_or(StatusCode::BAD_GATEWAY);
                let ct = resp
                    .headers()
                    .get("content-type")
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("application/json"));
                let stream = resp.bytes_stream();
                let mut r = Response::new(Body::from_stream(stream));
                *r.status_mut() = st_code;
                r.headers_mut().insert(header::CONTENT_TYPE, ct);
                return Ok(r);
            }
            Ok(resp) => {
                last_err = format!("HTTP {}", resp.status());
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
        if upstream["type"].as_str() == Some("strata") {
            let _ = ensure_loaded(&st.http, &cfg).await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    Err(api_err(StatusCode::BAD_GATEWAY, last_err))
}

async fn status_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config_cached(&st.db);
    let gkey = get_gemini_api_key(&st.db);
    let unified = get_unified_status(&st.http, &cfg, &gkey).await;
    Ok(Json(unified))
}

async fn strata_wake_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config_cached(&st.db);
    let res = send_wol(&cfg)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(res))
}

async fn strata_load_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let mut cfg = load_config_cached(&st.db);
    if let Some(Json(b)) = body {
        if let Some(m) = b["model"].as_str() {
            if cfg.get("strata").and_then(|v| v.as_object()).is_some() {
                cfg["strata"]["model"] = json!(m);
            }
        }
    }
    let res = ensure_loaded(&st.http, &cfg)
        .await
        .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({"ok": true, "result": res})))
}

async fn strata_unload_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config_cached(&st.db);
    let res = unload_model(&st.http, &cfg).await;
    Ok(Json(res))
}
