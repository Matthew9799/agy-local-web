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
    get_provider_upstream, get_unified_status_fresh_with_db, get_unified_status_with_db,
    internal_proxy_token,
};
use crate::strata::send_wol;
use crate::util::json_string_map;
use crate::AppState;

use super::common::{api_err, ApiErr, AuthSession, RequireRoot};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/internal/llm/:token/v1/*path",
            any(internal_llm_proxy_handler).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/api/status", get(status_handler))
        .route("/api/strata/wake", post(strata_wake_handler))
        .route("/api/strata/load", post(strata_load_handler))
        .route("/api/strata/unload", post(strata_unload_handler))
        .route("/api/engine/wake", post(strata_wake_handler))
        .route("/api/engine/load", post(strata_load_handler))
        .route("/api/engine/unload", post(strata_unload_handler))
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
    // INVARIANT: `/internal/llm/:token/` is strictly loopback-only; the
    // ephemeral per-process token is defense-in-depth behind this peer check.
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
    let (validated_url, addrs) =
        crate::util::validate_outbound_url_resolved_addrs(&target_url, false, false)
            .await
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e))?;
    let pinned_holder;
    let proxy_client: &reqwest::Client = if !addrs.is_empty()
        && validated_url
            .host_str()
            .is_some_and(|h| h.trim_matches(['[', ']']).parse::<IpAddr>().is_err())
    {
        pinned_holder =
            crate::util::build_pinned_client(&validated_url, &addrs, Duration::from_secs(20), None)
                .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e))?;
        &pinned_holder
    } else {
        &st.manager.http
    };
    let ak = upstream["api_key"].as_str().unwrap_or("");
    let extra_hdrs = json_string_map(&upstream["extra_headers"]);
    let ptype = upstream["type"].as_str().unwrap_or("");
    let can_auto_load = matches!(
        ptype,
        "strata" | "llama_cpp" | "ollama" | "lm_studio" | "vllm"
    );
    let eff_key = crate::strata::effective_api_key(ak);

    let mut last_err = String::from("Upstream unavailable");
    let mut last_status = 0u16;
    for attempt in 0..3 {
        let mut req = proxy_client
            .request(method.clone(), validated_url.as_str())
            .body(body.clone());
        if let Some(ct) = headers.get("content-type").and_then(|v| v.to_str().ok()) {
            req = req.header("content-type", ct);
        }
        if let Some(k) = eff_key {
            req = req.bearer_auth(k);
        }
        req = crate::strata::apply_validated_extra_headers(req, &extra_hdrs, eff_key.is_some());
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
                last_err = e.without_url().to_string();
            }
        }
        if can_auto_load && attempt == 0 {
            let _ = crate::engines::load_engine_model(&st.http, &cfg, None, &json!({})).await;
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
    let mut cfg = load_config_cached(&st.db);
    let gkey = get_gemini_api_key(&st.db);
    if q.backend.as_deref() == Some("gemini") && cfg["provider"]["type"].as_str() != Some("gemini")
    {
        if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
            p.insert("type".to_string(), json!("gemini"));
            p.insert("api_key".to_string(), json!(gkey));
            p.insert("model".to_string(), json!("auto"));
        }
    }
    if let Some(m) = q
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
            p.insert("model".to_string(), json!(m));
        }
        if cfg["provider"]["type"].as_str() == Some("strata") {
            if let Some(s) = cfg.get_mut("strata").and_then(|v| v.as_object_mut()) {
                s.insert("model".to_string(), json!(m));
            }
        }
    }
    let fresh = q.force.is_some();
    let mut unified = if fresh {
        get_unified_status_fresh_with_db(&st.http, &cfg, &gkey, Some(&st.db)).await
    } else {
        get_unified_status_with_db(&st.http, &cfg, &gkey, Some(&st.db), false).await
    };
    if let Some(obj) = unified.as_object_mut() {
        obj.insert("gemini_configured".to_string(), json!(!gkey.is_empty()));
        obj.insert(
            "host_exec".to_string(),
            json!(crate::config::host_exec_available()),
        );
        obj.insert(
            "idle_unload_minutes".to_string(),
            st.db
                .get_setting("idle_unload_minutes")
                .unwrap_or(json!(30)),
        );
        obj.insert(
            "compaction_token_threshold".to_string(),
            json!(cfg["agent"]["compaction_token_threshold"]
                .as_i64()
                .unwrap_or(96000)),
        );
    }
    Ok(Json(unified))
}

#[derive(Deserialize, Default)]
struct StatusQuery {
    /// Presence of `force` (any value, e.g. the frontend's `force=1`) bypasses
    /// the short status cache so offline/standby recovery shows immediately.
    #[serde(default)]
    force: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    backend: Option<String>,
}

async fn strata_wake_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config_cached(&st.db);
    let res = send_wol(&cfg)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(res))
}

async fn strata_load_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    super::common::OptionalJson(body): super::common::OptionalJson<crate::contracts::StrataLoadReq>,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config(&st.db);
    let b = body.unwrap_or_default();
    let req_model = b.model.as_deref().filter(|s| !s.trim().is_empty());
    let mut opts = b.extra;
    if let Some(m) = b.model.as_ref() {
        opts.insert("model".to_string(), json!(m));
    }
    if let Some(idle) = b.idle_unload_minutes {
        opts.insert("idle_unload_minutes".to_string(), json!(idle));
    }
    opts.entry("idle_unload_minutes".to_string())
        .or_insert_with(|| {
            st.db
                .get_setting("idle_unload_minutes")
                .unwrap_or(json!(30))
        });
    let mut res =
        crate::engines::load_engine_model(&st.http, &cfg, req_model, &Value::Object(opts)).await;
    crate::strata::probe_clear();
    if res["ok"].as_bool() == Some(true) {
        crate::llama_slots::reset_golden_ready_with_reason("proxy::strata_load_handler");
    }
    if let Some(obj) = res.as_object_mut() {
        let model_val = obj.get("model").cloned().unwrap_or_else(|| json!("ready"));
        obj.entry("status".to_string())
            .or_insert_with(|| json!({"model": model_val}));
    }
    Ok(Json(res))
}

async fn strata_unload_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    super::common::OptionalJson(body): super::common::OptionalJson<
        crate::contracts::StrataUnloadReq,
    >,
) -> Result<Json<Value>, ApiErr> {
    let cfg = load_config(&st.db);
    let b = body.unwrap_or_default();
    let req_model = b.model.as_deref().filter(|s| !s.trim().is_empty());
    let mut raw = b.extra;
    if let Some(m) = b.model.as_ref() {
        raw.insert("model".to_string(), json!(m));
    }
    let res =
        crate::engines::unload_engine_model(&st.http, &cfg, req_model, &Value::Object(raw)).await;
    crate::strata::probe_clear();
    if res["ok"].as_bool() == Some(true) {
        crate::llama_slots::reset_golden_ready_with_reason("proxy::strata_unload_handler");
    }
    Ok(Json(res))
}
