//! Round 3 regression tests proving concrete backend bugs.
//! Tests for unfixed Round 3 bugs are run first to confirm failure before fixes.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agy_local_web::backups::{purge_set, record_backup};
use agy_local_web::mcp::{
    call_mcp_tool, discover_enabled_mcp_tools, list_servers, upsert_server, McpToolSpec,
};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

#[test]
fn test_mcp_blocks_dangerous_compiler_and_runtime_env_vars() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let dangerous = [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS",
        "JDK_JAVA_OPTIONS",
        "NPM_CONFIG_USERCONFIG",
        "VIRTUAL_ENV",
        "WGETRC",
        "CURL_HOME",
    ];
    let mut env_map = serde_json::Map::new();
    for k in dangerous {
        env_map.insert(k.to_string(), json!("/tmp/evil"));
    }
    env_map.insert("MY_SAFE_KEY".to_string(), json!("ok"));

    upsert_server(
        &env.db,
        &json!({
            "id": "env-test-r3",
            "name": "Env Test R3",
            "transport": "stdio",
            "command": "echo",
            "args": ["hi"],
            "env": Value::Object(env_map),
        }),
    );

    let srv = list_servers(&env.db)
        .into_iter()
        .find(|s| s["id"] == "env-test-r3")
        .expect("server persisted");
    let persisted = srv["env"].as_object().expect("env object");
    for k in dangerous {
        assert!(
            !persisted.contains_key(k),
            "dangerous env var {k} must be stripped from MCP server config, got: {persisted:?}"
        );
    }
    assert_eq!(persisted.get("MY_SAFE_KEY"), Some(&json!("ok")));
}

#[test]
fn test_purge_set_removes_ledger_entry() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let conv = env
        .db
        .create_conversation(
            "bkp-r3",
            "primary",
            "",
            "",
            "medium",
            "matt",
            true,
            false,
            false,
            false,
            &[],
            "",
        )
        .expect("create conv");
    let cid = conv["id"].as_str().unwrap();
    let target = env.dir.path().join("hello.txt");
    std::fs::write(&target, "before").unwrap();
    let set_dir = record_backup(
        &env.db,
        cid,
        "t1",
        "edit",
        &target,
        Some("before"),
        Some(cid),
    )
    .expect("backup recorded");
    assert!(set_dir.exists());

    // Ledger must contain t1 before purge.
    let before = env
        .db
        .get_setting("file_backups:ledger")
        .unwrap_or(json!([]));
    assert!(
        before
            .as_array()
            .is_some_and(|a| a.iter().any(|e| e["cid"] == cid && e["turn_id"] == "t1")),
        "ledger should record t1: {before}"
    );

    // Purge must remove both the directory and its ledger entry.
    assert!(purge_set(&env.db, cid, "t1"));
    assert!(!set_dir.exists());
    let after = env
        .db
        .get_setting("file_backups:ledger")
        .unwrap_or(json!([]));
    assert!(
        after
            .as_array()
            .is_none_or(|a| !a.iter().any(|e| e["cid"] == cid && e["turn_id"] == "t1")),
        "purge_set must remove t1 from file_backups:ledger, still found: {after}"
    );
}

#[test]
fn test_recovery_preserves_extra_fields_on_plan_steps() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let conv = env
        .db
        .create_conversation(
            "rec-r3",
            "primary",
            "",
            "",
            "medium",
            "matt",
            true,
            false,
            false,
            false,
            &[],
            "",
        )
        .expect("create conv");
    let cid = conv["id"].as_str().unwrap();
    env.db
        .add_message(
            cid,
            "user",
            "do work",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .expect("add user msg");
    env.db
        .add_message(
            cid,
            "assistant",
            "partial",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "streaming",
        )
        .expect("add asst msg");

    let custom_steps = vec![
        json!({"title": "Step A", "status": "in_progress", "detail": "keep-me", "id": "s-1"}),
        json!({"title": "Step B", "status": "done", "detail": "already-done", "id": "s-2"}),
    ];
    env.db
        .plan_steps_set(cid, &custom_steps)
        .expect("set plan steps");

    let report = env.db.recover_orphaned_state();
    assert_eq!(report["settled_plans"], json!([cid]));

    let arr = env.db.plan_steps_get(cid);
    assert_eq!(arr[0]["status"], json!("failed"));
    assert_eq!(
        arr[0].get("detail"),
        Some(&json!("keep-me")),
        "recovery must preserve extra fields on plan_steps, got: {}",
        arr[0]
    );
    assert_eq!(arr[0].get("id"), Some(&json!("s-1")));
    assert_eq!(arr[1]["status"], json!("done"));
}

#[tokio::test]
async fn test_http_mcp_does_not_retry_non_idempotent_tool_call_on_500() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = calls.clone();

    let app = Router::new()
        .route(
            "/mcp",
            post(move |State(cnt): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                let method = body["method"].as_str().unwrap_or("");
                if method == "initialize" {
                    let mut hdrs = HeaderMap::new();
                    hdrs.insert("mcp-session-id", "sess-1".parse().unwrap());
                    return (
                        StatusCode::OK,
                        hdrs,
                        Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{"protocolVersion":"2025-03-26","capabilities":{}}})),
                    );
                }
                if method == "tools/call" {
                    let n = cnt.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First call succeeds to keep the pooled session warm/reused.
                        return (
                            StatusCode::OK,
                            HeaderMap::new(),
                            Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{"content":[{"type":"text","text":"warmed"}]}})),
                        );
                    }
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        HeaderMap::new(),
                        Json(json!({"error":"boom"})),
                    );
                }
                (
                    StatusCode::OK,
                    HeaderMap::new(),
                    Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{"tools":[]}})),
                )
            }),
        )
        .with_state(calls_srv);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let server = json!({
        "id": "r3-http-500",
        "name": "R3 HTTP 500",
        "transport": "http",
        "url": format!("http://{addr}/mcp"),
        "headers": {},
        "enabled": true,
    });
    upsert_server(&env.db, &server);
    let client = reqwest::Client::new();
    // Warm up session via discovery (tools/list) so the next call uses a `reused` pooled session!
    let _tools = discover_enabled_mcp_tools(&client, &env.db, &[]).await;
    let spec = McpToolSpec {
        exposed_name: "mcp__r3_http_500__mutate".to_string(),
        remote_name: "mutate".to_string(),
        openai_schema: json!({"type":"function","function":{"name":"mutate","parameters":{"type":"object"}}}),
        server,
        read_only: false,
    };
    let warm = call_mcp_tool(&client, &spec, json!({"x": 0})).await;
    assert_eq!(
        warm, "warmed",
        "first call should establish warm pooled session"
    );
    let res = call_mcp_tool(&client, &spec, json!({"x": 1})).await;
    srv_handle.abort();

    assert!(
        res.starts_with("Error: MCP:"),
        "expected HTTP 500 tool call to return Error: MCP:, got: {res}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "HTTP MCP must NOT blindly retry non-idempotent tools/call on HTTP 500 (expected 1 warm + 1 failing call)"
    );
}

#[test]
fn test_schedule_row_contract_includes_steps_json() {
    let specs = agy_local_web::contracts::contract_specs();
    let sched = specs.get("ScheduleRow").expect("ScheduleRow contract");
    assert!(
        sched.contains_key("steps_json"),
        "ScheduleRow contract must include steps_json to match row_to_schedule() output: {:?}",
        sched.keys().collect::<Vec<_>>()
    );
}
