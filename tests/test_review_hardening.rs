//! Regression tests for review hardening items:
//! - Static asset `ETag` + `If-None-Match` -> `304 Not Modified`
//! - Authenticated root-only `GET /api/metrics`
//! - `db::try_get_messages`, `has_user_message`, `get_last_assistant_usage`
//! - `db::try_list_schedules`, `list_enabled_schedules` (uses partial index)
//! - `AgentManager::max_concurrent_turns()` bounds & `pg_queue_full_count()`

mod common;

use agy_local_web::agent::AgentManager;
use axum::http::{header, Method, StatusCode};
use serde_json::json;

#[tokio::test]
async fn test_static_asset_etag_and_304_not_modified() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let (st, hdrs, body) = env
        .request_raw(Method::GET, "/static/js/core.js", None, false)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!body.is_empty());
    let etag = hdrs
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("static asset must emit ETag header")
        .to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'));

    // Conditional GET with exact ETag returns 304 and empty body.
    let req = axum::http::Request::builder()
        .method(Method::GET)
        .uri("/static/js/core.js")
        .header(header::IF_NONE_MATCH, etag.as_str())
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = tower::ServiceExt::oneshot(env.router.clone(), req)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    let bytes = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert!(bytes.is_empty(), "304 response body must be empty");

    // Weak ETag list matching works too.
    let req_w = axum::http::Request::builder()
        .method(Method::GET)
        .uri("/static/js/core.js")
        .header(header::IF_NONE_MATCH, format!("\"other\", W/{etag}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let resp_w = tower::ServiceExt::oneshot(env.router.clone(), req_w)
        .await
        .unwrap();
    assert_eq!(resp_w.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn test_metrics_endpoint_requires_root_and_reports_saturation_fields() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    // Unauthenticated rejected.
    let (st_unauth, _, _) = env.request(Method::GET, "/api/metrics", None, false).await;
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

    // Login as root test user.
    let (st_login, _, _) = env
        .request(
            Method::POST,
            "/api/auth/login",
            Some(json!({"username": env.username, "password": env.password})),
            false,
        )
        .await;
    assert_eq!(st_login, StatusCode::OK);

    let (st_ok, body, _) = env.request(Method::GET, "/api/metrics", None, true).await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(body["ok"], json!(true));
    assert!(body["active_turns"].is_u64());
    assert!(body["max_concurrent_turns"].as_u64().unwrap_or(0) >= 1);
    assert!(body["tool_blocking_available"].as_u64().unwrap_or(0) >= 1);
    assert!(body["pg_pool_queue_full"].is_u64());
    assert!(body["uptime_s"].is_u64());
}

#[test]
fn test_bounded_db_queries_try_variants_and_turn_cap() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    let conv = env
        .db
        .create_conversation(
            "Bounded Query Test",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "m",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap();

    assert!(!env.db.has_user_message(cid));
    assert!(env.db.get_last_assistant_usage(cid).is_none());

    env.db
        .add_message(
            cid,
            "user",
            "hi",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    assert!(env.db.has_user_message(cid));

    env.db
        .add_message(
            cid,
            "assistant",
            "hello",
            "",
            &json!([]),
            &json!({"prompt_tokens": 1234, "cache_n": 1100}),
            &json!([]),
            "done",
        )
        .unwrap();
    assert_eq!(env.db.get_last_assistant_usage(cid), Some((1234, 1100)));
    assert_eq!(env.db.try_get_messages(cid).unwrap().len(), 2);

    // Schedules: only enabled schedules returned by list_enabled_schedules.
    env.db
        .create_schedule(
            "EnabledJob",
            "0 * * * *",
            "ping",
            "",
            "auto",
            "",
            true,
            None,
            &[],
        )
        .unwrap();
    env.db
        .create_schedule(
            "DisabledJob",
            "0 * * * *",
            "pong",
            "",
            "auto",
            "",
            false,
            None,
            &[],
        )
        .unwrap();
    let all = env.db.try_list_schedules().unwrap();
    assert_eq!(all.len(), 2);
    let enabled = env.db.list_enabled_schedules();
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled[0]["name"], json!("EnabledJob"));

    // Pool saturation counter starts at zero.
    assert_eq!(env.db.pg_queue_full_count(), 0);

    // Global turn cap defaults to 12 and respects AGY_MAX_CONCURRENT_TURNS.
    let prev = std::env::var("AGY_MAX_CONCURRENT_TURNS").ok();
    std::env::remove_var("AGY_MAX_CONCURRENT_TURNS");
    assert_eq!(AgentManager::max_concurrent_turns(), 12);
    std::env::set_var("AGY_MAX_CONCURRENT_TURNS", "4");
    assert_eq!(AgentManager::max_concurrent_turns(), 4);
    std::env::set_var("AGY_MAX_CONCURRENT_TURNS", "999");
    assert_eq!(AgentManager::max_concurrent_turns(), 12);
    match prev {
        Some(v) => std::env::set_var("AGY_MAX_CONCURRENT_TURNS", v),
        None => std::env::remove_var("AGY_MAX_CONCURRENT_TURNS"),
    }
}
