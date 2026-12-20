//! Internal LLM retry proxy and unified provider / Strata control routes.

use std::time::Duration;

use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as AxumPath, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::get_gemini_api_key;
use crate::auth::constant_time_eq;
use crate::config::{load_config, load_config_cached};
use crate::providers::{
    get_provider_upstream, get_unified_status, get_unified_status_fresh, internal_proxy_token,
};
use crate::strata::{ensure_loaded, send_wol, unload_model};
use crate::util::json_string_map;
use crate::AppState;

use super::common::{api_err, ApiErr, AuthSession};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/internal/llm/:token/v1/*path",
            any(internal_llm_proxy_handler).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/status", get(status_handler))
        .route("/api/strata/wake", post(strata_wake_handler))
        .route("/api/strata/load", post(strata_load_handler))
        .route("/api/strata/unload", post(strata_unload_handler))
}

async fn internal_llm_proxy_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    AxumPath((token, path)): AxumPath<(String, String)>,
    RawQuery(raw_query): RawQuery,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiErr> {
    let canonical_ip: IpAddr = addr.ip().to_canonical();
    if !canonical_ip.is_loopback() {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "Internal LLM proxy only accepts loopback peers",
        ));
    }
    if !constant_time_eq(token.as_bytes(), internal_proxy_token().as_bytes()) {
        return Err(api_err(StatusCode::FORBIDDEN, "Invalid proxy token"));
    }
    let clean_path = path.trim_start_matches('/');
    if clean_path.contains("..")
        || clean_path.contains('\\')
        || clean_path.contains('?')
        || clean_path.contains('#')
        || clean_path.chars().any(|c| c.is_control())
    {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid proxy path"));
    }
    let cfg = load_config_cached(&st.db);
    let upstream = get_provider_upstream(&cfg);
    let base = upstream["base_url"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let mut target_url = format!("{base}/{clean_path}");
    if let Some(q) = raw_query.filter(|s| !s.is_empty()) {
        target_url.push('?');
        target_url.push_str(&q);
    }
    let ak = upstream["api_key"].as_str().unwrap_or("");
    let extra_hdrs = json_string_map(&upstream["extra_headers"]);
    let is_strata = upstream["type"].as_str() == Some("strata");

    let mut last_err = String::from("Upstream unavailable");
    let mut last_status = 0u16;
    for attempt in 0..3 {
        let mut req = st
            .manager
            .http
            .request(method.clone(), &target_url)
            .body(body.clone());
        if let Some(ct) = headers.get("content-type").and_then(|v| v.to_str().ok()) {
            req = req.header("content-type", ct);
        }
        if !ak.is_empty() && ak != "none" {
            req = req.bearer_auth(ak);
        }
        for (hk, hv) in &extra_hdrs {
            if !hk.is_empty() && !hv.is_empty() {
                req = req.header(hk, hv);
            }
        }
        match req.send().await {
            Ok(resp) if resp.status().as_u16() != 503 || attempt == 2 => {
                last_status = resp.status().as_u16();
                let st_code =
                    StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
                let ct = resp
                    .headers()
                    .get("content-type")
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("application/json"));
                let stream = resp.bytes_stream();
                let mut r = Response::new(Body::from_stream(stream));
                *r.status_mut() = st_code;
                r.headers_mut().insert(header::CONTENT_TYPE, ct);
                r.headers_mut()
                    .insert("x-accel-buffering", HeaderValue::from_static("no"));
                r.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache, no-transform"),
                );
                // A live 200 from the engine means it just served a real
                // completion: drop cached probe state so the sidebar indicator
                // reflects the true state on the very next poll.
                if last_status == 200 {
                    crate::strata::probe_clear();
                }
                return Ok(r);
            }
            Ok(resp) => {
                last_status = resp.status().as_u16();
                last_err = format!("HTTP {}", resp.status());
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
        if is_strata {
            let _ = ensure_loaded(&st.http, &cfg).await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    // Engine never answered successfully after retries: clear cached positive
    // status so the indicator flips offline on the next poll instead of riding
    // a stale green probe cache.
    if last_status != 0 && !matches!(last_status, 401 | 403) {
        crate::strata::probe_clear();
    }
    Err(api_err(StatusCode::BAD_GATEWAY, last_err))
}

async fn status_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<StatusQuery>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config_cached(&st.db);
    let gkey = get_gemini_api_key(&st.db);
    let fresh = q.force.is_some();
    let unified = if fresh {
        get_unified_status_fresh(&st.http, &cfg, &gkey).await
    } else {
        get_unified_status(&st.http, &cfg, &gkey).await
    };
    Ok(Json(unified))
}

#[derive(Deserialize, Default)]
struct StatusQuery {
    /// Presence of `force` (any value, e.g. the frontend's `force=1`) bypasses
    /// the short status cache so offline/standby recovery shows immediately.
    #[serde(default)]
    force: Option<String>,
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
    let mut cfg = load_config(&st.db);
    let up = get_provider_upstream(&cfg);
    if up["type"].as_str() == Some("llama_cpp") {
        let res = crate::strata::llama_cpp_ensure_loaded(&st.http, &cfg).await;
        let _ = crate::strata::probe_clear();
        return Ok(Json(res));
    }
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
    let cfg = load_config(&st.db);
    let up = get_provider_upstream(&cfg);
    if up["type"].as_str() == Some("llama_cpp") {
        return Ok(Json(crate::strata::llama_cpp_unload(&st.http, &cfg).await));
    }
    let res = unload_model(&st.http, &cfg).await;
    Ok(Json(res))
}
