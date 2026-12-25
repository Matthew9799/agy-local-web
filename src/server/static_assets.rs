//! Public PWA assets, static asset fallback, health, and build metadata routes.

use std::path::{Component, Path};
use std::sync::OnceLock;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::AppState;

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

fn uptime_secs() -> u64 {
    PROCESS_START.get_or_init(Instant::now).elapsed().as_secs()
}

fn compute_etag(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("\"{}\"", hex::encode(&h.finalize()[..12]))
}

fn if_none_match_hit(headers: &HeaderMap, etag: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|part| {
        let t = part.trim().trim_start_matches("W/");
        t == "*" || t == etag
    })
}

#[derive(RustEmbed)]
#[folder = "app/static/"]
struct StaticAssets;

pub(super) fn routes() -> Router<AppState> {
    let _ = PROCESS_START.get_or_init(Instant::now);
    Router::new()
        .route("/", get(index_handler))
        .route("/favicon.ico", get(favicon_handler))
        .route("/apple-touch-icon.png", get(apple_icon_handler))
        .route("/apple-touch-icon-precomposed.png", get(apple_icon_handler))
        .route("/sw.js", get(sw_handler))
        .route("/manifest.json", get(manifest_handler))
        .route("/static/*path", get(static_handler))
        .route("/api/health", get(health_handler))
        .route("/api/build", get(build_handler))
        .route("/api/metrics", get(metrics_handler))
}

fn validate_static_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\\') || rel.contains("..") || rel == "BUILD_ID" {
        return false;
    }
    Path::new(rel)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

async fn serve_static_rel(
    state: &AppState,
    req_headers: &HeaderMap,
    rel: &str,
    cache_control: &str,
    extra_headers: &[(&str, &str)],
) -> Response {
    if !validate_static_rel(rel) {
        return (StatusCode::BAD_REQUEST, "Invalid path").into_response();
    }
    let disk_path = state.static_dir.join(rel);
    let disk_bytes = if let (Ok(base_canon), Ok(file_canon)) = (
        tokio::fs::canonicalize(&state.static_dir).await,
        tokio::fs::canonicalize(&disk_path).await,
    ) {
        if file_canon.starts_with(&base_canon)
            && tokio::fs::metadata(&file_canon)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
        {
            tokio::fs::read(&file_canon).await.ok()
        } else {
            None
        }
    } else {
        None
    };
    let bytes_opt = disk_bytes.or_else(|| StaticAssets::get(rel).map(|f| f.data.into_owned()));
    let Some(bytes) = bytes_opt else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let etag = compute_etag(&bytes);
    let is_304 = if_none_match_hit(req_headers, &etag);
    let mut resp = if is_304 {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        r
    } else {
        let mime = mime_guess::from_path(rel).first_or_octet_stream();
        let mut r = Response::new(Body::from(bytes));
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(mime.as_ref())
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );
        r
    };
    if let Ok(ev) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, ev);
    }
    if let Ok(hv) = HeaderValue::from_str(cache_control) {
        resp.headers_mut().insert(header::CACHE_CONTROL, hv);
    }
    for (k, v) in extra_headers {
        if let (Ok(hn), Ok(hv)) = (
            header::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(hn, hv);
        }
    }
    resp
}

async fn index_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    serve_static_rel(&st, &headers, "index.html", "no-cache", &[]).await
}

async fn favicon_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    serve_static_rel(&st, &headers, "favicon.ico", "public, max-age=86400", &[]).await
}

async fn apple_icon_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    serve_static_rel(
        &st,
        &headers,
        "apple-touch-icon.png",
        "public, max-age=86400",
        &[],
    )
    .await
}

async fn sw_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    serve_static_rel(
        &st,
        &headers,
        "sw.js",
        "no-cache",
        &[("Service-Worker-Allowed", "/")],
    )
    .await
}

async fn manifest_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    serve_static_rel(&st, &headers, "manifest.json", "no-cache", &[]).await
}

async fn static_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let rel = path.trim_start_matches('/');
    if !validate_static_rel(rel) {
        return (StatusCode::BAD_REQUEST, "Invalid path").into_response();
    }
    let cc = if rel.starts_with("vendor/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    serve_static_rel(&st, &headers, rel, cc, &[]).await
}

async fn health_handler(State(st): State<AppState>) -> Json<Value> {
    // Review fix (P2): keep the unauthenticated liveness probe minimal — the
    // Docker healthcheck only needs a 200 + service name. Version/build details
    // are disclosed via the authenticated /api/build endpoint instead.
    Json(json!({
        "ok": true,
        "service": "agy-local-web",
        "active_turns": st.manager.active_turns_count(),
    }))
}

async fn build_handler(
    _auth: super::common::AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, super::common::ApiErr> {
    Ok(Json(json!({
        "service": "agy-local-web",
        "version": st.version,
        "build_id": st.build_id,
    })))
}

async fn metrics_handler(
    _auth: super::common::RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, super::common::ApiErr> {
    Ok(Json(json!({
        "ok": true,
        "service": "agy-local-web",
        "uptime_s": uptime_secs(),
        "active_turns": st.manager.active_turns_count(),
        "max_concurrent_turns": crate::agent::AgentManager::max_concurrent_turns(),
        "tool_blocking_available": crate::agent::tool_blocking_semaphore().available_permits(),
        "pg_pool_queue_full": st.db.pg_queue_full_count(),
    })))
}
